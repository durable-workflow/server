//! A value comes back as it was sent: `{}` stays an object and `[]` a list,
//! an object whose names are digits stays an object, `1.0` stays a decimal,
//! and a text keeps its spaces. Every place that takes a caller's own data
//! is sent the same value here and read back.
use super::*;

fn value() -> Value {
    json!({"nothing":{},"none":[],"numbered":{"0":"a","1":"b"},"fifth":{"5":"e"},"whole":1.0,"half":0.5,
        "large":9007199254740993_i64,"spaced":" x ","blank":"","null":null,"deep":[{"inner":{}},[],[{}]]})
}

/// The same value as a payload.
fn payload(value: &Value) -> Payload {
    match value {
        Value::Null => Payload::Null,
        Value::Bool(flag) => Payload::Boolean(*flag),
        Value::Number(number) => number.as_i64().map_or_else(|| Payload::Double(number.as_f64().unwrap()), Payload::Long),
        Value::String(text) => Payload::String(text.clone()),
        Value::Array(items) => Payload::Array(items.iter().map(payload).collect()),
        Value::Object(fields) => Payload::Map(fields.iter().map(|(name, value)| (name.clone(), payload(value))).collect()),
    }
}

fn decoded(envelope: &Value) -> Payload {
    ValueCodec::new().unwrap().decode(envelope["blob"].as_str().unwrap()).unwrap()
}

/// The differences found, so that one run names all of them.
#[derive(Default)]
struct Found(Vec<String>);

impl Found {
    fn same(&mut self, place: &str, read: &Value) {
        self.equal(place, read, &value());
    }

    fn equal(&mut self, place: &str, read: &Value, sent: &Value) {
        if read != sent {
            self.0.push(format!("{place}\n    sent {sent}\n    read {read}"));
        }
    }

    fn none(self) {
        assert!(self.0.is_empty(), "values changed on the way:\n{}", self.0.join("\n"));
    }
}

async fn ok(app: &Router, method: &str, path: &str, body: Value) -> Value {
    let (status, body) = request(app, method, path, body).await;
    assert!(status.is_success(), "{method} {path}: {status} {body}");
    body
}

async fn event(app: &Router, run: &Value, kind: &str) -> Value {
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    history.as_array().unwrap().iter().rfind(|event| event["event_type"] == kind)
        .unwrap_or_else(|| panic!("no {kind} in {history}"))["payload"].clone()
}

#[tokio::test]
async fn in_a_workflow() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let mut found = Found::default();
    ok(&app, "POST", "/api/worker/register", json!({"worker_id":"worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":["act"],"capabilities":["memo_upserts"]})).await;
    let memo = json!({"order":value(),"empty":{},"list":[],"numbered":{"0":"a"}});
    let started = ok(&app, "POST", "/api/workflows", json!({"workflow_id":"run","workflow_type":"echo","task_queue":"test",
        "input":[value()],"memo":memo})).await;
    let run = ok(&app, "GET", "/api/workflows/run", Value::Null).await;
    found.equal("input", &run["input"], &json!([value()]));
    found.equal("memo", &run["memo"], &memo);
    let list = ok(&app, "GET", "/api/workflows", Value::Null).await;
    if let Some(listed) = list["workflows"][0].get("memo") {
        found.equal("memo in the list", listed, &memo);
    }
    found.equal("memo in WorkflowStarted", &event(&app, &started, "WorkflowStarted").await["memo"], &memo);

    let task = poll(&app, "worker", "workflow").await;
    let upserted = json!({"order":value()});
    let (status, body) = finish_task(&app, &task, json!([
        {"type":"upsert_memo","entries":envelope(payload(&upserted))},
        {"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![])),
            "retry_policy":{"max_attempts":1}}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run = ok(&app, "GET", "/api/workflows/run", Value::Null).await;
    found.same("upserted memo", &run["memo"]["order"]);
    assert_eq!(decoded(&event(&app, &started, "MemoUpserted").await["entries"]), payload(&upserted), "MemoUpserted");

    let activity = poll(&app, "worker", "activity").await;
    let path = |action: &str| format!("/api/worker/activity-tasks/{}/{action}", activity["task_id"].as_str().unwrap());
    let who = json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":"worker"});
    let mut beat = who.clone();
    beat["details"] = value();
    ok(&app, "POST", &path("heartbeat"), beat).await;
    let recorded = event(&app, &started, "ActivityHeartbeatRecorded").await;
    found.same("heartbeat details", recorded.get("details").or_else(|| recorded.pointer("/progress/details")).unwrap_or(&recorded));
    let mut failure = who;
    failure["failure"] = json!({"message":"m","type":"T","details":value(),"diagnostics":value(),
        "runtime_diagnostics":value()});
    ok(&app, "POST", &path("fail"), failure).await;
    let failed = event(&app, &started, "ActivityFailed").await;
    for name in ["details", "diagnostics", "runtime_diagnostics"] {
        found.same(&format!("failure {name}"), &failed["exception"][name]);
        found.same(&format!("failure {name} of the activity"), &failed["activity"]["exception"][name]);
    }
    found.none();
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn in_a_schedule_and_a_stream() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let mut found = Found::default();
    let memo = json!({"order":value(),"empty":{}});
    ok(&app, "POST", "/api/schedules", json!({"schedule_id":"s","spec":{"intervals":[{"every":"PT1H"}]},
        "action":{"workflow_type":"echo","task_queue":"test","input":[value()]},"memo":memo})).await;
    let schedule = ok(&app, "GET", "/api/schedules/s", Value::Null).await;
    found.equal("schedule memo", &schedule["memo"], &memo);
    assert_eq!(decoded(&schedule["action"]["input"]), payload(&json!([value()])), "schedule input");
    let trigger = ok(&app, "POST", "/api/schedules/s/trigger", json!({})).await;
    let run = ok(&app, "GET", &format!("/api/workflows/{}", trigger["workflow_id"].as_str().unwrap()), Value::Null).await;
    found.equal("input of the scheduled run", &run["input"], &json!([value()]));

    let started = start(&app, "streaming").await;
    let stream = format!("/api/workflows/streaming/runs/{}/streams/out", started["run_id"].as_str().unwrap());
    ok(&app, "POST", &format!("{stream}/items"), json!({"items":[{"payload":value()},{"payload":{}},{"payload":[]}]})).await;
    let items = ok(&app, "GET", &format!("{stream}/items"), Value::Null).await;
    for (index, sent) in [value(), json!({}), json!([])].iter().enumerate() {
        found.equal(&format!("stream item {index}"), &items["items"][index]["payload"], sent);
    }
    found.none();
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn in_the_service_catalog() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let mut found = Found::default();
    let endpoint = "/api/service-endpoints/pay";
    let service = "/api/service-endpoints/pay/services/billing";
    let operation = "/api/service-endpoints/pay/services/billing/operations/charge";
    let binding = json!({"activity_type":"charge","extra":value()});
    for (parent, own, body, documents) in [
        ("/api/service-endpoints", endpoint, json!({"endpoint_name":"pay"}), vec!["metadata"]),
        ("/api/service-endpoints/pay/services", service, json!({"service_name":"billing"}), vec!["metadata"]),
        ("/api/service-endpoints/pay/services/billing/operations", operation, json!({"operation_name":"charge",
            "operation_mode":"async","handler_binding_kind":"activity_execution","handler_target_reference":"charge"}),
            vec!["metadata", "handler_binding", "retry_policy", "cancellation_policy", "idempotency_policy"]),
    ] {
        let mut body = body;
        for document in &documents {
            body[*document] = if *document == "handler_binding" { binding.clone() } else { value() };
        }
        ok(&app, "POST", parent, body).await;
        let read = ok(&app, "GET", own, Value::Null).await;
        for document in documents {
            let sent = if document == "handler_binding" { binding.clone() } else { value() };
            found.equal(&format!("{own} {document}"), &read[document], &sent);
        }
    }
    found.none();
    runtime.close().await;
    database.remove().await;
}
