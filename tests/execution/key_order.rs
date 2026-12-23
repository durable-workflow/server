use super::*;

// Plain JSON is stored as sent (Server #2107), in its order, and several
// invalid search attributes on a start are reported in request order.

async fn started(app: &Router, id: &str, input: Value) -> (StatusCode, Value) {
    request(app, "POST", "/api/workflows",
        json!({"workflow_id": id, "workflow_type": "echo", "task_queue": "test", "input": input})).await
}

async fn stored_input(app: &Router, id: &str) -> (Value, Value) {
    let (status, body) = request(app, "GET", &format!("/api/workflows/{id}"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (body["input"].clone(), body["input_envelope"]["blob"].clone())
}

#[tokio::test]
async fn plain_input_keeps_document_order() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());

    // A nested map is encoded in document order, not sorted.
    let (status, body) = started(&app, "nested-map", json!([{"zeta": 1, "alpha": {"yak": 2, "bee": 3}}, "x"])).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(stored_input(&app, "nested-map").await.1,
        json!("wwHioz3/VYAiNwwEDgQIemV0YQQCCmFscGhhDgQGeWFrBAQGYmVlBAYAAAoCeAA="));

    // A signal's plain arguments are stored the same way.
    let run = body_run(&app, "nested-map").await;
    let (status, body) = request(&app, "POST", "/api/workflows/nested-map/signal/go",
        json!({"input": [{"zeta": 1, "alpha": 2}]})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let history = run_history(&app, &json!("nested-map"), &run).await;
    let received: Vec<_> = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "SignalReceived").collect();
    assert_eq!(received[0]["payload"]["arguments"]["blob"], json!("wwHioz3/VYAiNwwCDgQIemV0YQQCCmFscGhhBAQAAA=="));

    runtime.close().await;
    database.remove().await;
}

/// The values a stored Avro envelope holds, in their stored order.
fn arguments(envelope: &Value) -> Payload {
    ValueCodec::new().unwrap().decode(envelope["blob"].as_str().unwrap()).unwrap()
}

/// The Avro value of a JSON value: every object is a map.
fn payload(value: &Value) -> Payload {
    match value {
        Value::Null => Payload::Null,
        Value::Bool(value) => Payload::Boolean(*value),
        Value::Number(value) => value.as_i64().map_or_else(|| Payload::Double(value.as_f64().unwrap()), Payload::Long),
        Value::String(value) => Payload::String(value.clone()),
        Value::Array(values) => Payload::Array(values.iter().map(payload).collect()),
        Value::Object(values) => Payload::Map(values.iter().map(|(key, value)| (key.clone(), payload(value))).collect()),
    }
}

/// What used to change on the way: member names, space around a text, an
/// empty text, an empty object, and names that are numbers.
fn order() -> Value {
    json!({"order_id":"order-001","text":"  indented\n","empty":"","options":{},"by_position":{"0":"a","1":"b"},
        "by_number":{"7":"g"},"list":[" y ","",{}],"codec":"h264"})
}

// An object is one argument, wherever plain input is read, and nothing in it
// changes. A list holds the arguments.
#[tokio::test]
async fn json_input_arrives_as_it_was_sent() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "worker", json!(["echo"]), json!(["act"])).await;
    let one = payload(&json!([order()]));

    for (id, input, expected) in [
        ("object", order(), json!([order()])),
        ("list", json!([order(), " a ", ""]), json!([order(), " a ", ""])),
        ("empty-object", json!({}), json!([{}])),
        ("empty-list", json!([]), json!([])),
        ("only-a-codec", json!({"codec":"h264"}), json!([{"codec":"h264"}])),
    ] {
        let (status, body) = started(&app, id, input).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (_, run) = request(&app, "GET", &format!("/api/workflows/{id}"), Value::Null).await;
        assert_eq!(arguments(&run["input_envelope"]), payload(&expected), "{id}");
        assert_eq!(run["input"], expected, "{id}");
    }

    let last_signal = async |id: &str| {
        let run = body_run(&app, id).await;
        let history = run_history(&app, &json!(id), &run).await;
        let received = history.as_array().unwrap().iter().rfind(|event| event["event_type"] == "SignalReceived").unwrap().clone();
        arguments(&received["payload"]["arguments"])
    };
    let run = body_run(&app, "object").await;
    for path in ["/api/workflows/object/signal/go".to_owned(), format!("/api/workflows/object/runs/{}/signal/go", run.as_str().unwrap())] {
        let (status, body) = request(&app, "POST", &path, json!({"input": order()})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(last_signal("object").await, one, "{path}");
    }
    let (status, body) = request(&app, "POST", "/api/workflows/both/signal-with-start/go",
        json!({"workflow_type":"echo","task_queue":"test","input":order(),"signal_input":order(),"request_id":"both"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(last_signal("both").await, one);
    let (_, run) = request(&app, "GET", "/api/workflows/both", Value::Null).await;
    assert_eq!(arguments(&run["input_envelope"]), one);

    let (status, body) = request(&app, "POST", "/api/bridge-adapters/webhook/shop", json!({"action":"start_workflow","idempotency_key":"k1",
        "target":{"workflow_type":"echo","workflow_id":"bridged","task_queue":"test"},"input":order()})).await;
    assert!(status.is_success(), "{body}");
    let (_, run) = request(&app, "GET", "/api/workflows/bridged", Value::Null).await;
    assert_eq!(arguments(&run["input_envelope"]), one);

    let (status, body) = request(&app, "POST", "/api/activities",
        json!({"activity_id":"alone","activity_type":"act","task_queue":"test","input":order()})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let task = poll(&app, "worker", "activity").await;
    assert_eq!(arguments(&task["arguments"]), one, "{task}");

    // An envelope is recognized by its codec beside a payload, and a wrong
    // codec there is still refused.
    for codec in ["json", "avro-json"] {
        let (status, body) = started(&app, "refused", json!({"codec":codec,"blob":"x"})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body["errors"]["input.codec"][0].as_str().unwrap().starts_with("unsupported_payload_codec"), "{body}");
    }
    runtime.close().await;
    database.remove().await;
}

// A memo keeps its values too, at a start and in a schedule.
#[tokio::test]
async fn a_memo_is_read_back_as_it_was_sent() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let memo = json!({"note":" a ","empty":"","order":order()});
    let (status, body) = request(&app, "POST", "/api/workflows",
        json!({"workflow_id":" noted ","workflow_type":"echo","task_queue":"test","memo":memo})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (_, run) = request(&app, "GET", "/api/workflows/noted", Value::Null).await;
    assert_eq!(run["memo"], memo);
    let (status, body) = request(&app, "POST", "/api/schedules", json!({"schedule_id":"noted","spec":{"intervals":[{"every":"PT1H"}]},
        "action":{"workflow_type":"echo","task_queue":"test"},"memo":memo})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (_, schedule) = request(&app, "GET", "/api/schedules/noted", Value::Null).await;
    assert_eq!(schedule["memo"], memo, "{schedule}");
    runtime.close().await;
    database.remove().await;
}

async fn body_run(app: &Router, id: &str) -> Value {
    request(app, "GET", &format!("/api/workflows/{id}"), Value::Null).await.1["run_id"].clone()
}

#[tokio::test]
async fn several_invalid_start_search_attributes_keep_request_order() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = request(&app, "POST", "/api/workflows", json!({"workflow_id": "attribute-errors",
        "workflow_type": "echo", "task_queue": "test", "input": ["x"],
        "search_attributes": {"Zz": ["l"], "9bad": "x", "Aa": {"m": 1}}})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["errors"]["search_attributes"], json!([
        "Search attribute [Zz] must be a scalar value or null unless it is registered as keyword_list.",
        "Search attribute key [9bad] must start with a letter and contain only letters, numbers, and underscores.",
        "Search attribute [Aa] must be a scalar value or null unless it is registered as keyword_list.",
    ]));
    runtime.close().await;
    database.remove().await;
}
