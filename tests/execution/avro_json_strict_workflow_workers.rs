//! Server #1598 W3: `DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED` serves a
//! workflow worker registered with `avro_json_strict_v1` without ever
//! sending it binary Avro.
//!
//! - Registration names the unmet condition, and an accepted one is
//!   confirmed with version 2 and `phase: "workflow"`.
//! - A strict poll needs the registration's token.
//! - Every workflow-task surface it reads (workflow polls, `…/history`
//!   pages, update validations and queries) is Avro JSON, checked by a
//!   walker that fails on any binary payload. It writes Avro JSON only.
//! - A run whose history it cannot read is marked at claim and left, visibly,
//!   to a binary worker; a task whose first response cannot fit is released
//!   with no attempt spent and marked. Nothing fails.
//! - Rolled back, the strict worker is refused and the binary worker
//!   claims everything.
use super::*;
use std::collections::BTreeMap;

const STRICT: &str = "avro_json_strict_v1";
const RESPONSES: &str = "avro_json_workflow_task_responses_v1";
/// Server #1794: the same projection, named for its map-order promise.
const RESPONSES_V2: &str = "avro_json_workflow_task_responses_v2";
const FRAME: &str = "wwHioz3/VYAiNw";
const METRIC: &str = "dw_avro_json_strict_declines_total";
const QUEUE: &str = "w3-queue";

#[derive(Clone)]
struct Worker {
    id: String,
    token: String,
}

fn value(member: &str) -> Payload {
    Payload::Map(BTreeMap::from([
        ("member".into(), Payload::String(member.into())),
        ("big".into(), Payload::Long(9_007_199_254_740_993)),
        ("mixed".into(), Payload::Array(vec![
            Payload::Bytes(vec![0, 255, 10]), Payload::Double(1.5), Payload::Boolean(true), Payload::Null,
            Payload::Map(BTreeMap::from([("z".into(), Payload::Long(-1)), ("a".into(), Payload::String("λ".into()))])),
        ])),
    ]))
}

/// The Avro JSON datum of a value, as a worker with no Avro library writes it.
fn datum(value: &Payload) -> Value {
    let branch = |name: &str, field: &str, inner: Value| {
        json!({"value": {format!("durable_workflow.protocol.{name}"): {field: inner}}})
    };
    match value {
        Payload::Null => json!({"value": null}),
        Payload::Boolean(flag) => branch("BooleanValue", "boolean", json!(flag)),
        Payload::Long(number) => branch("LongValue", "long", json!(number)),
        Payload::Double(number) => branch("DoubleValue", "double", json!(number)),
        Payload::Bytes(bytes) => branch("BytesValue", "bytes", json!(bytes.iter().map(|byte| char::from(*byte)).collect::<String>())),
        Payload::String(text) => branch("StringValue", "string", json!(text)),
        Payload::Array(items) => branch("ArrayValue", "items", Value::Array(items.iter().map(datum).collect())),
        Payload::Map(entries) => branch("MapValue", "entries",
            Value::Object(entries.iter().map(|(key, item)| (key.clone(), datum(item))).collect())),
    }
}

/// An Avro JSON payload member.
fn avro_json(value: &Payload) -> Value {
    json!({"codec": "avro-json", "value": datum(value)})
}

fn handler(member: &str) -> Payload {
    Payload::Array(vec![Payload::Array(vec![value(member)])])
}

fn decompressed(page: &Value) -> Value {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let bytes = STANDARD.decode(page["history_events_compressed"].as_str().unwrap()).unwrap();
    let raw = match page["history_events_encoding"].as_str().unwrap() {
        "gzip" => miniz_oxide::inflate::decompress_to_vec(&bytes[10..bytes.len() - 8]).unwrap(),
        _ => miniz_oxide::inflate::decompress_to_vec(&bytes).unwrap(),
    };
    serde_json::from_slice(&raw).unwrap()
}

/// The paths of binary payloads (envelopes or bare frames) in a response,
/// and how many Avro JSON payloads it holds. Every Avro JSON payload must be
/// one complete Value.
fn payloads(node: &Value, path: &str, binary: &mut Vec<String>, json: &mut usize) {
    match node {
        Value::Object(fields) => {
            match fields.get("codec").and_then(Value::as_str) {
                Some("avro") => return binary.push(path.to_owned()),
                Some("avro-json") => {
                    ValueCodec::new().unwrap().transcode_avro_json(fields["value"].to_string().as_bytes(), usize::MAX)
                        .unwrap_or_else(|error| panic!("{path}: {error:?}"));
                    *json += 1;
                    return;
                }
                _ => {}
            }
            if fields.contains_key("history_events_compressed") {
                payloads(&decompressed(node), &format!("{path}.history_events_compressed"), binary, json);
            }
            for (key, value) in fields {
                if key != "server_capabilities" {
                    payloads(value, &format!("{path}.{key}"), binary, json);
                }
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                payloads(item, &format!("{path}.{index}"), binary, json);
            }
        }
        Value::String(text) if text.starts_with(FRAME) => binary.push(path.to_owned()),
        _ => {}
    }
}

/// A strict worker's response: nothing binary, and at least `minimum` Avro
/// JSON payloads.
fn assert_json(response: &Value, minimum: usize, at: &str) {
    let (mut binary, mut json) = (Vec::new(), 0);
    payloads(response, "", &mut binary, &mut json);
    assert!(binary.is_empty(), "{at}: binary payloads at {binary:?} in {response}");
    assert!(json >= minimum, "{at}: {json} Avro JSON payloads, expected {minimum}: {response}");
}

async fn post(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    Box::pin(request_protocol(app, "POST", path, body, "1.20")).await
}

fn parameter() -> Value {
    json!([{"name":"value","position":0,"type":"array","required":true,"variadic":false,"default_available":false,"allows_null":false}])
}

fn registration(id: &str, flags: &[&str], activities: Value) -> Value {
    let mut capabilities = vec!["workflow_updates", "query_tasks", "update_validation_tasks", "memo_upserts"];
    capabilities.extend_from_slice(flags);
    json!({"worker_id":id,"task_queue":QUEUE,"runtime":"python",
        "supported_workflow_types":["echo"],"supported_activity_types":activities,"capabilities":capabilities,
        "workflow_command_contracts":{"echo":{"signals":["note"],"signal_contracts":[{"name":"note","parameters":parameter()}],
            "updates":["set"],"update_validators":["set"],"update_contracts":[{"name":"set","parameters":parameter()}],
            "queries":["state"],"query_contracts":[{"name":"state","parameters":[]}]}}})
}

async fn register_strict(app: &Router, id: &str) -> (Worker, Value) {
    let (status, body) = post(app, "/api/worker/register", registration(id, &[RESPONSES, STRICT], json!([]))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    (Worker { id: id.to_owned(), token: body["registration_token"].as_str().unwrap().to_owned() }, body)
}

async fn register_binary(app: &Router, id: &str) -> Worker {
    let (status, body) = post(app, "/api/worker/register", registration(id, &[], json!(["act"]))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    Worker { id: id.to_owned(), token: body["registration_token"].as_str().unwrap_or_default().to_owned() }
}

async fn refused_registration(app: &Router, flags: &[&str]) -> Value {
    let (status, body) = post(app, "/api/worker/register", registration("w3-refused", flags, json!([]))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "avro_json_strict_unavailable", "{body}");
    body["detail"].clone()
}

async fn start(app: &Router, workflow: &str, input: Value) -> Value {
    let (status, body) = request(app, "POST", "/api/workflows", json!({"workflow_id":workflow,"workflow_type":"echo",
        "task_queue":QUEUE,"input":input})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

/// A poll by `worker`, with its token; `wait` seconds long.
async fn poll(app: &Router, worker: &Worker, kind: &str, wait: u64) -> (StatusCode, Value) {
    post(app, &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id":worker.id,"task_queue":QUEUE,"timeout_seconds":wait,"registration_token":worker.token})).await
}

/// The strict worker's leased task of `kind` for `workflow`, checked by the walker.
async fn strict_claim(app: &Router, worker: &Worker, kind: &str, workflow: &str, minimum: usize) -> Value {
    let (status, answer) = poll(app, worker, kind, 2).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["task"]["workflow_id"], workflow, "{answer}");
    assert_json(&answer, minimum, &format!("{kind} poll for {workflow}"));
    answer["task"].clone()
}

fn task_path(task: &Value, operation: &str) -> String {
    format!("/api/worker/workflow-tasks/{}/{operation}", task["task_id"].as_str().unwrap())
}

async fn complete(app: &Router, worker: &Worker, task: &Value, commands: Value) -> Value {
    let mut body = completion(task, commands);
    body["registration_token"] = json!(worker.token);
    let (status, answer) = post(app, &task_path(task, "complete"), body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["recorded"], true, "{answer}");
    answer
}

async fn metrics(app: &Router) -> String {
    let request = Request::builder().method("GET").uri("/metrics").header("authorization", "Bearer test-token")
        .body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    String::from_utf8(to_bytes(response.into_body(), 4 * 1024 * 1024).await.unwrap().to_vec()).unwrap()
}

fn declines(text: &str, reason: &str) -> u64 {
    let line = format!("{METRIC}{{reason=\"{reason}\"}} ");
    text.lines().find_map(|row| row.strip_prefix(&line)).map_or(0, |count| count.parse().unwrap())
}

async fn describe_run(app: &Router, workflow: &str, run: &Value) -> Value {
    let (status, body) = request(app, "GET", &format!("/api/workflows/{workflow}/runs/{}", run.as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn queue_view(app: &Router) -> Value {
    let (status, body) = request(app, "GET", &format!("/api/task-queues/{QUEUE}"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// One run through every surface a strict workflow worker reads, start
/// input to completion, with a binary activity worker beside it.
async fn every_surface(app: &Router, strict: &Worker, binary: &Worker) {
    let main = "w3-main";
    start(app, main, envelope(Payload::Array(vec![value("start-input")]))).await;

    // Start input; it writes a side effect, a memo and an activity, all
    // in Avro JSON.
    let task = strict_claim(app, strict, "workflow", main, 2).await;
    complete(app, strict, &task, json!([
        {"type":"record_side_effect","result":avro_json(&value("side-effect"))},
        {"type":"upsert_memo","entries":avro_json(&Payload::Map(BTreeMap::from([("k".into(), value("memo"))])))},
        {"type":"schedule_activity","activity_type":"act","arguments":avro_json(&Payload::Array(vec![value("activity-input")]))},
    ])).await;
    // The binary worker runs the activity.
    let (status, activity) = post(app, "/api/worker/activity-tasks/poll",
        json!({"worker_id":binary.id,"task_queue":QUEUE,"timeout_seconds":2})).await;
    assert_eq!(status, StatusCode::OK, "{activity}");
    let activity = activity["task"].clone();
    assert!(activity["arguments"]["blob"].is_string(), "{activity}");
    let (status, body) = post(app, &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
        json!({"lease_owner":binary.id,"activity_attempt_id":activity["activity_attempt_id"],
            "result":envelope(value("activity-result"))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The activity result.
    let task = strict_claim(app, strict, "workflow", main, 5).await;
    complete(app, strict, &task, json!([{"type":"open_signal_wait","signal_name":"note"}])).await;

    // A signal.
    let (status, body) = request(app, "POST", &format!("/api/workflows/{main}/signal/note"),
        json!({"input":envelope(handler("signal"))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let task = strict_claim(app, strict, "workflow", main, 6).await;
    // `…/history` pages of two events, each Avro JSON.
    let mut token = Value::Null;
    let mut events = Vec::new();
    loop {
        let (status, page) = post(app, &task_path(&task, "history"), json!({"lease_owner":strict.id,
            "workflow_task_attempt":task["workflow_task_attempt"],"next_history_page_token":token,"history_page_size":2,
            "registration_token":strict.token})).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_json(&page, 0, "history page");
        events.extend(page["history_events"].as_array().unwrap().iter().cloned());
        token = page["next_history_page_token"].clone();
        if token.is_null() {
            break;
        }
    }
    assert_json(&json!(events), 6, "every history page");
    complete(app, strict, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await;

    // An update through its validator.
    let update = {
        let app = app.clone();
        tokio::spawn(async move {
            request(&app, "POST", &format!("/api/workflows/{main}/update/set"),
                json!({"input":envelope(handler("update")),"wait_for":"accepted","request_id":"w3-update"})).await
        })
    };
    let validation = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let (status, answer) = poll(app, strict, "update-validation", 1).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            if answer["task"].is_object() {
                break answer;
            }
            assert!(!update.is_finished(), "the update ended before it was validated");
        }
    }).await.expect("the validation is offered");
    assert_json(&validation, 2, "update validation");
    let (status, body) = post(app, &format!("/api/worker/update-validation-tasks/{}/approve",
        validation["task"]["update_validation_task_id"].as_str().unwrap()), json!({"lease_owner":strict.id,
            "update_validation_attempt":validation["task"]["update_validation_attempt"],"registration_token":strict.token})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, accepted) = update.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let task = strict_claim(app, strict, "workflow", main, 6).await;
    complete(app, strict, &task, json!([{"type":"complete_update","update_id":accepted["update_id"],
        "result":avro_json(&value("update-result"))}])).await;

    // A query.
    let run = task["run_id"].as_str().unwrap().to_owned();
    let waiting = {
        let app = app.clone();
        tokio::spawn(async move {
            request(&app, "POST", &format!("/api/workflows/{main}/runs/{run}/query/state"),
                json!({"input":envelope(Payload::Array(vec![]))})).await
        })
    };
    let query = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let (status, answer) = poll(app, strict, "query", 1).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            if answer["task"].is_object() {
                break answer;
            }
            assert!(!waiting.is_finished(), "the query ended before it was offered");
        }
    }).await.expect("the query is offered");
    assert_json(&query, 2, "query task");
    let (status, body) = post(app, &format!("/api/worker/query-tasks/{}/complete", query["task"]["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":strict.id,"query_task_attempt":query["task"]["query_task_attempt"],
            "result_envelope":avro_json(&value("query-result")),"registration_token":strict.token})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, answered) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answered}");

    // The workflow result, and nothing in the run stored as Avro JSON.
    let (status, body) = request(app, "POST", &format!("/api/workflows/{main}/signal/note"),
        json!({"input":envelope(handler("last"))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let task = strict_claim(app, strict, "workflow", main, 8).await;
    complete(app, strict, &task, json!([{"type":"complete_workflow","result":avro_json(&value("workflow-result"))}])).await;
    let (status, export) = request(app, "GET", &format!("/api/workflows/{main}/runs/{}/history/export", task["run_id"].as_str().unwrap()),
        Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{export}");
    assert!(!export.to_string().contains("avro-json"), "{export}");
}

/// A run whose input is a protected frame: no strict worker can read it.
/// The strict claim marks it and leaves it to the binary worker, which
/// claims its first attempt.
async fn unreadable_history(app: &Router, strict: &Worker, binary: &Worker) {
    let fixture: Value = serde_json::from_str(include_str!("../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let started = start(app, "w3-protected", fixture["input"].clone()).await;
    let before = declines(&metrics(app).await, "history_not_value");
    let (status, answer) = poll(app, strict, "workflow", 1).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(answer["task"].is_null(), "{answer}");
    assert_eq!(declines(&metrics(app).await, "history_not_value"), before + 1);
    let view = describe_run(app, "w3-protected", &started["run_id"]).await;
    assert_eq!(view["avro_json_strict"]["workflow_task"]["eligible"], false, "{view}");
    assert_eq!(view["avro_json_strict"]["workflow_task"]["reason"], "history_not_value", "{view}");
    let queue = queue_view(app).await;
    assert_eq!(queue["avro_json_strict"]["ineligible_ready_workflow_tasks"], 1, "{queue}");
    assert_eq!(queue["avro_json_strict"]["reasons"]["history_not_value"], 1, "{queue}");
    // A marked task is skipped before claiming: no second decline.
    let (_, answer) = poll(app, strict, "workflow", 0).await;
    assert!(answer["task"].is_null(), "{answer}");
    assert_eq!(declines(&metrics(app).await, "history_not_value"), before + 1);
    let (status, answer) = poll(app, binary, "workflow", 2).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["task"]["workflow_id"], "w3-protected", "{answer}");
    assert_eq!(answer["task"]["workflow_task_attempt"], 1, "{answer}");
    // The binary worker leaves the run open, so it can be queried and updated.
    let task = answer["task"].clone();
    let (status, body) = post(app, &task_path(&task, "complete"), completion(&task, json!([{"type":"start_timer","delay_seconds":3600}]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A query on that run: the strict worker is not offered it, and it is
    // not marked; the binary worker answers it.
    let run = started["run_id"].as_str().unwrap().to_owned();
    let waiting = {
        let app = app.clone();
        tokio::spawn(async move {
            request(&app, "POST", &format!("/api/workflows/w3-protected/runs/{run}/query/state"),
                json!({"input":envelope(Payload::Array(vec![]))})).await
        })
    };
    let skipped = declines(&metrics(app).await, "history_not_value");
    let query = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let (status, answer) = poll(app, strict, "query", 1).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert!(answer["task"].is_null(), "the strict worker was offered the query: {answer}");
            if declines(&metrics(app).await, "history_not_value") > skipped {
                break;
            }
        }
    }).await;
    query.expect("the strict query poll passes over the query");
    let (status, answer) = post(app, "/api/worker/query-tasks/poll",
        json!({"worker_id":binary.id,"task_queue":QUEUE,"timeout_seconds":2})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, body) = post(app, &format!("/api/worker/query-tasks/{}/complete", answer["task"]["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":binary.id,"query_task_attempt":answer["task"]["query_task_attempt"],
            "result_envelope":envelope(Payload::Long(7))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, answered) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answered}");

    // An update on that run: its validation goes to the binary worker.
    let update = {
        let app = app.clone();
        tokio::spawn(async move {
            request(&app, "POST", "/api/workflows/w3-protected/update/set",
                json!({"input":envelope(handler("update")),"wait_for":"accepted","request_id":"w3-protected-update"})).await
        })
    };
    let skipped = declines(&metrics(app).await, "history_not_value");
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let (status, answer) = poll(app, strict, "update-validation", 1).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert!(answer["task"].is_null(), "the strict worker was offered the validation: {answer}");
            if declines(&metrics(app).await, "history_not_value") > skipped {
                break;
            }
        }
    }).await.expect("the strict validation poll passes over the update");
    let (status, answer) = post(app, "/api/worker/update-validation-tasks/poll",
        json!({"worker_id":binary.id,"task_queue":QUEUE,"timeout_seconds":2})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, body) = post(app, &format!("/api/worker/update-validation-tasks/{}/approve",
        answer["task"]["update_validation_task_id"].as_str().unwrap()), json!({"lease_owner":binary.id,
            "update_validation_attempt":answer["task"]["update_validation_attempt"]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, accepted) = update.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");

    // The update's workflow task is marked again at the strict claim, and
    // the binary worker completes the run.
    let (_, answer) = poll(app, strict, "workflow", 1).await;
    assert!(answer["task"].is_null(), "{answer}");
    let (status, answer) = poll(app, binary, "workflow", 2).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let task = answer["task"].clone();
    assert_eq!(task["workflow_id"], "w3-protected", "{answer}");
    let (status, body) = post(app, &task_path(&task, "complete"), completion(&task, json!([
        {"type":"complete_update","update_id":accepted["update_id"],"result":envelope(Payload::Null)},
        {"type":"complete_workflow","result":envelope(Payload::Null)}]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A run whose unreadable payload is past the first page a strict poll
/// would send: the claim still reads the whole history, so the strict worker
/// never holds a lease whose later page it cannot read.
async fn unreadable_later_event(app: &Router, strict: &Worker, binary: &Worker) {
    let fixture: Value = serde_json::from_str(include_str!("../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let started = start(app, "w3-late", envelope(Payload::Long(1))).await;
    let (status, answer) = poll(app, binary, "workflow", 2).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let task = answer["task"].clone();
    assert_eq!(task["workflow_id"], "w3-late", "{answer}");
    let (status, body) = post(app, &task_path(&task, "complete"), completion(&task, json!([
        {"type":"record_side_effect","result":fixture["side_effect_result"]["blob"],"payload_codec":"avro"},
        {"type":"open_signal_wait","signal_name":"note"}]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = request(app, "POST", "/api/workflows/w3-late/signal/note", json!({"input":envelope(handler("late"))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let before = declines(&metrics(app).await, "history_not_value");
    // A one-event first page would be readable on its own.
    let (status, answer) = post(app, "/api/worker/workflow-tasks/poll", json!({"worker_id":strict.id,"task_queue":QUEUE,
        "timeout_seconds":1,"history_page_size":1,"registration_token":strict.token})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(answer["task"].is_null(), "{answer}");
    assert_eq!(declines(&metrics(app).await, "history_not_value"), before + 1);
    let view = describe_run(app, "w3-late", &started["run_id"]).await;
    assert_eq!(view["avro_json_strict"]["workflow_task"]["reason"], "history_not_value", "{view}");
    let (status, answer) = poll(app, binary, "workflow", 2).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let task = answer["task"].clone();
    assert_eq!(task["workflow_id"], "w3-late", "{answer}");
    assert_eq!(task["workflow_task_attempt"], 1, "{answer}");
    let (status, body) = post(app, &task_path(&task, "complete"), completion(&task, json!([{"type":"complete_workflow",
        "result":envelope(Payload::Null)}]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A run whose start input fits alone but not twice: its first response
/// (the task's `workflow_arguments` and the `WorkflowStarted` event) cannot
/// fit even shortened. The strict claim is released with no attempt spent
/// and marked `response_over_budget`.
async fn response_over_budget(app: &Router, strict: &Worker, binary: &Worker) {
    let wide = envelope(Payload::Array(vec![Payload::String("w".repeat(1_100_000))]));

    // A completion's carried poll claims the wide run: the completion is
    // recorded, and that task is returned and the poll dropped.
    start(app, "w3-carrier", envelope(Payload::Long(1))).await;
    let carrier = strict_claim(app, strict, "workflow", "w3-carrier", 1).await;
    let carried = start(app, "w3-wide-carried", wide.clone()).await;
    let before = declines(&metrics(app).await, "response_over_budget");
    let mut body = completion(&carrier, json!([{"type":"complete_workflow","result":avro_json(&Payload::Null)}]));
    body["registration_token"] = json!(strict.token);
    body["workflow_poll"] = json!({"worker_id":strict.id,"task_queue":QUEUE,"poll_request_id":"w3-carried","timeout_seconds":0});
    let (status, answer) = post(app, &task_path(&carrier, "complete"), body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["recorded"], true, "{answer}");
    assert!(answer.get("workflow_poll").is_none(), "{answer}");
    assert_json(&answer, 0, "completion with a declined carried poll");
    assert!(declines(&metrics(app).await, "response_over_budget") > before);
    let view = describe_run(app, "w3-wide-carried", &carried["run_id"]).await;
    assert_eq!(view["avro_json_strict"]["workflow_task"]["reason"], "response_over_budget", "{view}");
    let (status, answer) = post(app, "/api/worker/workflow-tasks/poll", json!({"worker_id":binary.id,"task_queue":QUEUE,
        "timeout_seconds":2,"history_page_size":1})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["task"]["workflow_id"], "w3-wide-carried");
    assert_eq!(answer["task"]["workflow_task_attempt"], 1, "no attempt was spent");
    let task = answer["task"].clone();
    let (status, body) = post(app, &task_path(&task, "complete"), completion(&task, json!([{"type":"complete_workflow",
        "result":envelope(Payload::Null)}]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A plain strict poll.
    let started = start(app, "w3-wide", wide).await;
    let before = declines(&metrics(app).await, "response_over_budget");
    let (status, answer) = poll(app, strict, "workflow", 1).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(answer["task"].is_null(), "{answer}");
    assert!(declines(&metrics(app).await, "response_over_budget") > before);
    let view = describe_run(app, "w3-wide", &started["run_id"]).await;
    assert_eq!(view["avro_json_strict"]["workflow_task"]["reason"], "response_over_budget", "{view}");
    // One-event pages keep the binary answer within the test client's read.
    let (status, answer) = post(app, "/api/worker/workflow-tasks/poll", json!({"worker_id":binary.id,"task_queue":QUEUE,
        "timeout_seconds":2,"history_page_size":1})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["task"]["workflow_id"], "w3-wide");
    assert_eq!(answer["task"]["workflow_task_attempt"], 1, "no attempt was spent");
    let task = answer["task"].clone();
    let (status, body) = post(app, &task_path(&task, "complete"), completion(&task, json!([{"type":"complete_workflow",
        "result":envelope(Payload::Null)}]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A poll that gives such a task back goes on under its request ID, and
    // gets the next task that its worker can read.
    let wide = envelope(Payload::Array(vec![Payload::String("w".repeat(1_100_000))]));
    start(app, "w3-wide-first", wide).await;
    start(app, "w3-narrow-next", envelope(Payload::Long(1))).await;
    let (status, answer) = post(app, "/api/worker/workflow-tasks/poll", json!({"worker_id":strict.id,"task_queue":QUEUE,
        "timeout_seconds":5,"poll_request_id":"w3-goes-on","registration_token":strict.token})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["task"]["workflow_id"], "w3-narrow-next", "{}", answer["poll_status"]);
    complete(app, strict, &answer["task"], json!([{"type":"complete_workflow","result":avro_json(&Payload::Null)}])).await;
    let (status, answer) = post(app, "/api/worker/workflow-tasks/poll", json!({"worker_id":binary.id,"task_queue":QUEUE,
        "timeout_seconds":2,"history_page_size":1})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["task"]["workflow_id"], "w3-wide-first");
    let task = answer["task"].clone();
    let (status, body) = post(app, &task_path(&task, "complete"), completion(&task, json!([{"type":"complete_workflow",
        "result":envelope(Payload::Null)}]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Activity-phase flags a strict worker that also runs activities needs.
const ARGUMENTS: &str = "avro_json_activity_arguments_v1";
const DELIVERY: &str = "activity_delivery_release_v1";
/// The structural inline bound of the continuation test: a result of 2500
/// bytes above 0x7f fits as binary, but its Avro JSON (two bytes of UTF-8
/// each) does not.
const INLINE_LIMIT: usize = 4096;

/// One registration that is a strict activity worker and a strict, sticky
/// workflow worker: the only kind that can send a continuation v2 request.
async fn register_strict_both(app: &Router) -> Worker {
    let mut body = registration("w3-both", &["sticky_execution", "sticky_history_suffix", DELIVERY, ARGUMENTS, RESPONSES, STRICT],
        json!(["act"]));
    let entry = json!({"supported":true,"minimum_protocol_version":"1.18"});
    body["build_id"] = json!("build-1");
    body["capability_manifest"] = json!({"local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
        "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},"sticky_execution":entry,
        "sticky_history_suffix":{"supported":true,"minimum_protocol_version":"1.18","version":1}});
    let (status, body) = post(app, "/api/worker/register", body).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["avro_json_strict"], json!({"capability":STRICT,"version":2,"phase":"workflow","phases":["activity","workflow"]}));
    Worker { id: "w3-both".to_owned(), token: body["registration_token"].as_str().unwrap().to_owned() }
}

/// A continuation request of `version` (1 or 2) from the strict worker: it
/// claims the run's first workflow task, schedules an activity and seeds its
/// sticky cache with the tail, then claims and admits the activity through a
/// strict activity poll and completes it with `result` and a
/// `complete_workflow` command, carrying its workflow poll. Returns the
/// request's path and body, its answer and the run. Every response is
/// checked by the walker.
async fn strict_continuation(app: &Router, strict: &Worker, workflow: &str, version: i64, result: &Payload)
    -> (String, Value, Value, Value)
{
    let started = start(app, workflow, envelope(Payload::Array(vec![value("start-input")]))).await;
    let task = strict_claim(app, strict, "workflow", workflow, 2).await;
    let sticky = |task: &Value, through: &Value| json!({"worker_id":strict.id,"workflow_id":task["workflow_id"],
        "run_id":task["run_id"],"build_id":"build-1","ttl_seconds":300,"history_last_sequence":through});
    let mut body = completion(&task, json!([{"type":"schedule_activity","activity_type":"act",
        "arguments":avro_json(&Payload::Array(vec![value("activity-input")]))}]));
    body["registration_token"] = json!(strict.token);
    body["sticky_cache"] = sticky(&task, &task["history_last_sequence"]);
    body["continuation_tail"] = json!({"version":2});
    let (status, seeded) = post(app, &task_path(&task, "complete"), body).await;
    assert_eq!(status, StatusCode::OK, "{seeded}");
    assert_eq!(seeded["recorded"], true, "{seeded}");
    assert_json(&seeded, 1, "seeded continuation tail");
    let seeded_through = seeded["continuation_tail"]["last_sequence"].as_i64().unwrap();

    let (status, answer) = post(app, "/api/worker/activity-tasks/poll", json!({"worker_id":strict.id,"task_queue":QUEUE,
        "timeout_seconds":2,"poll_request_id":format!("{workflow}-activity"),"registration_token":strict.token})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["task"]["workflow_id"], workflow, "{answer}");
    assert_json(&answer, 1, "strict activity poll");
    let activity = answer["task"].clone();
    let fence = json!({"lease_owner":strict.id,"activity_attempt_id":activity["activity_attempt_id"],
        "registration_token":strict.token});
    let (status, admitted) = post(app, &format!("/api/worker/activity-tasks/{}/admit", activity["task_id"].as_str().unwrap()),
        fence.clone()).await;
    assert_eq!(status, StatusCode::OK, "{admitted}");
    // Admission records `ActivityStarted` after the seeded tail, and a
    // strict worker cannot carry its activity poll on the completion. Its
    // boundary is therefore read from the continuation history, which is
    // itself sent as Avro JSON.
    let (status, history) = post(app, &format!("/api/worker/activity-tasks/{}/continuation/history",
        activity["task_id"].as_str().unwrap()), fence.clone()).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["continuation"]["eligible"], true, "{history}");
    assert_json(&history, 2, "continuation history");
    let through = history["history_through_sequence"].clone();
    assert_eq!(through.as_i64(), Some(seeded_through + 1), "{history}");
    let last = history["history_last_event_id"].clone();

    let mut body = fence;
    body["result"] = avro_json(result);
    body["workflow_poll"] = json!({"worker_id":strict.id,"task_queue":QUEUE,"poll_request_id":format!("{workflow}-carried"),
        "timeout_seconds":0});
    let commands = json!([{"type":"complete_workflow","result":avro_json(&value("workflow-result"))}]);
    body["continuation"] = if version == 2 {
        json!({"version":2,"history_through_sequence":through,"history_last_event_id":last,
            "sticky_cache":sticky(&activity, &through),"commands":commands})
    } else {
        json!({"version":1,"history_through_sequence":through,"history_last_event_id":last,"commands":commands})
    };
    let path = format!("/api/worker/activity-tasks/{}/continuation/complete", activity["task_id"].as_str().unwrap());
    let (status, done) = post(app, &path, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["recorded"], true, "{done}");
    assert_eq!(done["continuation"]["version"], version, "{done}");
    (path, body, done, started["run_id"].clone())
}

/// A resend of a continuation returns the stored decision and records
/// nothing more.
async fn resend(app: &Router, path: &str, body: Value, done: &Value) {
    let (status, again) = post(app, path, body).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!((&again["recorded"], &again["continuation"]["outcome"], &again["continuation"]["reason"]),
        (&json!(false), &done["continuation"]["outcome"], &done["continuation"]["reason"]), "{again}");
    assert_json(&again, 0, "resent continuation");
}

/// Continuation v1 and v2 from a worker that is both a strict activity
/// worker and a strict workflow worker. When the resumed run's history
/// converts, the continuation is accepted (with an Avro JSON tail in v2).
/// When the activity's own result does not fit the inline bound as Avro
/// JSON, the carried claim marks the resumed task, the continuation declines
/// with `avro_json_projection` and the result is recorded; the task stays
/// ready, unspent and visible for a binary-capable worker. Nothing binary
/// is sent.
#[tokio::test]
async fn avro_json_strict_continuation_converts_or_declines() {
    let database = TestDatabase::new().await;
    // The structural bound goes first: the strict workflow phase reads it
    // when it is turned on.
    let runtime = database.open().await.unwrap()
        .with_structural_limits(durable_workflow_server::runtime::StructuralLimits {
            payload_bytes: Some(INLINE_LIMIT), ..Default::default() })
        .with_avro_json_activity_poll(true).with_avro_json_activity_worker_input(true)
        .with_avro_json_strict_activity_workers(true)
        .with_avro_json_workflow_worker_input(true).with_avro_json_workflow_task_responses(true)
        .with_avro_json_strict_workflow_workers(true);
    let app = router(runtime.clone());
    let strict = register_strict_both(&app).await;
    // A binary-capable worker of the same build, which resumes declined runs.
    let mut body = registration("w3-continuation-binary", &[], json!(["act"]));
    body["build_id"] = json!("build-1");
    let (status, body) = post(&app, "/api/worker/register", body).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let binary = Worker { id: "w3-continuation-binary".to_owned(),
        token: body["registration_token"].as_str().unwrap_or_default().to_owned() };
    let wide = Payload::Bytes(vec![0xff; 2500]);
    assert!(envelope(wide.clone())["blob"].as_str().unwrap().len() < INLINE_LIMIT);
    assert!(avro_json(&wide).to_string().len() > INLINE_LIMIT);

    for version in [2, 1] {
        // Converts: accepted, and the run completes.
        let workflow = format!("w3-v{version}-convert");
        let (path, body, done, run) = Box::pin(strict_continuation(&app, &strict, &workflow, version, &value("activity-result"))).await;
        assert_eq!(done["continuation"]["outcome"], "accepted", "{done}");
        assert_eq!(done["continuation"]["completion"]["run_id"], run, "{done}");
        assert_eq!(done["continuation"]["completion"]["run_status"], "completed", "{done}");
        if version == 2 {
            assert!(done["continuation_tail"]["history_events"].is_array(), "{done}");
            assert_json(&done["continuation_tail"], 2, "accepted continuation tail");
        }
        assert_json(&done, usize::from(version == 2) * 2, "accepted continuation");
        resend(&app, &path, body, &done).await;
        let view = describe_run(&app, &workflow, &run).await;
        assert_eq!(view["status"], "completed", "{view}");
        let (status, export) = request(&app, "GET", &format!("/api/workflows/{workflow}/runs/{}/history/export",
            run.as_str().unwrap()), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{export}");
        assert!(!export.to_string().contains("avro-json"), "{export}");

        // Declines: the result converts on the way in and is stored as
        // binary within the bound, but its Avro JSON exceeds the inline
        // bound, so the resumed run's history is unreadable as Avro JSON.
        let workflow = format!("w3-v{version}-decline");
        let before = declines(&metrics(&app).await, "history_over_budget");
        let (path, body, done, run) = Box::pin(strict_continuation(&app, &strict, &workflow, version, &wide)).await;
        assert_eq!(done["continuation"], json!({"version":version,"outcome":"declined","reason":"avro_json_projection"}), "{done}");
        assert!(done["next_task_id"].is_string(), "{done}");
        assert!(done.get("continuation_tail").is_none(), "{done}");
        assert!(done.pointer("/workflow_poll/answer/task").is_none_or(Value::is_null), "nothing was leased: {done}");
        assert_json(&done, 0, "declined continuation");
        assert!(declines(&metrics(&app).await, "history_over_budget") > before);
        resend(&app, &path, body, &done).await;
        let view = describe_run(&app, &workflow, &run).await;
        assert_eq!(view["avro_json_strict"]["workflow_task"], json!({"eligible":false,"reason":"history_over_budget",
            "task_id":done["next_task_id"]}), "{view}");
        let queue = queue_view(&app).await;
        assert_eq!(queue["avro_json_strict"]["ineligible_ready_workflow_tasks"], 1, "{queue}");
        assert_eq!(queue["avro_json_strict"]["reasons"]["history_over_budget"], 1, "{queue}");
        // The strict worker is not offered the marked task; its poll is
        // held for its wait and answers empty.
        let (status, answer) = poll(&app, &strict, "workflow", 1).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert!(answer["task"].is_null(), "{answer}");
        // The binary-capable worker resumes the run with the task's first
        // attempt.
        let (status, answer) = poll(&app, &binary, "workflow", 2).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let task = answer["task"].clone();
        assert_eq!((&task["task_id"], &task["workflow_task_attempt"]), (&done["next_task_id"], &json!(1)), "{answer}");
        let (status, body) = post(&app, &task_path(&task, "complete"), completion(&task, json!([{"type":"complete_workflow",
            "result":envelope(Payload::Null)}]))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let view = describe_run(&app, &workflow, &run).await;
        assert_eq!(view["status"], "completed", "{view}");
    }
    drop(app);
    runtime.close().await;
}

#[tokio::test]
async fn avro_json_strict_workflow_workers_are_never_sent_binary() {
    let database = TestDatabase::new().await;
    let base = || async { database.open().await.unwrap().with_avro_json_workflow_worker_input(true)
        .with_avro_json_workflow_task_responses(true) };

    // The workflow phase off: refused, naming why.
    let runtime = base().await;
    let app = router(runtime.clone());
    assert_eq!(refused_registration(&app, &[RESPONSES, STRICT]).await, "strict_switch_off");
    drop(app);
    let app = router(runtime.clone().with_avro_json_strict_activity_workers(true));
    assert_eq!(refused_registration(&app, &[RESPONSES, STRICT]).await, "workflow_phase_reserved");
    drop(app);
    // Under the `none` driver nothing is strict.
    let app = router(runtime.clone().with_avro_json_strict_workflow_workers(true).with_auth_options(true, false));
    assert_eq!(refused_registration(&app, &[RESPONSES, STRICT]).await, "identity_required");
    drop(app);
    runtime.close().await;

    let runtime = base().await.with_avro_json_strict_workflow_workers(true);
    let app = router(runtime.clone());
    assert_eq!(refused_registration(&app, &[STRICT]).await, "missing_capability");
    // The version 2 projection flag serves a strict worker as version 1 does.
    // The registration below replaces this one.
    let (status, body) = post(&app, "/api/worker/register", registration("w3-strict", &[RESPONSES_V2, STRICT], json!([]))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["avro_json_strict"], json!({"capability":STRICT,"version":2,"phase":"workflow","phases":["workflow"]}));
    let (strict, registered) = register_strict(&app, "w3-strict").await;
    assert_eq!(registered["avro_json_strict"], json!({"capability":STRICT,"version":2,"phase":"workflow","phases":["workflow"]}));
    let binary = register_binary(&app, "w3-binary").await;
    // A strict poll carries its registration's active token.
    let (status, body) = post(&app, "/api/worker/workflow-tasks/poll",
        json!({"worker_id":strict.id,"task_queue":QUEUE,"timeout_seconds":0})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "avro_json_strict_registration_token_required");
    // A well-formed token that is not the registration's active one.
    let mut other = strict.token.clone();
    let last = other.pop().unwrap();
    other.push(if last == 'a' { 'b' } else { 'a' });
    let stale = Worker { id: strict.id.clone(), token: other };
    let (status, body) = poll(&app, &stale, "workflow", 0).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    Box::pin(every_surface(&app, &strict, &binary)).await;
    Box::pin(unreadable_history(&app, &strict, &binary)).await;
    Box::pin(unreadable_later_event(&app, &strict, &binary)).await;
    Box::pin(response_over_budget(&app, &strict, &binary)).await;
    let text = metrics(&app).await;
    assert!(text.contains(&format!("{METRIC}{{reason=\"history_not_inline\"}} 0")), "{text}");
    // Under the `none` driver a stored strict registration's poll is
    // refused before any claim, as with the switch off.
    let anonymous = router(runtime.clone().with_auth_options(true, false));
    let (status, body) = poll(&anonymous, &strict, "workflow", 0).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"], "strict_switch_off", "{body}");
    drop(anonymous);
    drop(app);
    runtime.close().await;

    // Rollback: restarted with the workflow phase off on the same rows, the
    // strict worker is refused before any claim, and the binary worker
    // claims every task, marked or not.
    let runtime = base().await;
    let app = router(runtime.clone());
    start(&app, "w3-after", envelope(Payload::Long(1))).await;
    let (status, body) = poll(&app, &strict, "workflow", 0).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"], "strict_switch_off", "{body}");
    assert!(body["message"].as_str().is_some_and(|text| text.contains("DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED")), "{body}");
    let (status, answer) = poll(&app, &binary, "workflow", 2).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["task"]["workflow_id"], "w3-after", "{answer}");
    drop(app);
    runtime.close().await;
}

/// Server #1802: a side effect recorded by reference by a binary worker
/// without payload protection. A strict worker is never sent the reference:
/// its claim declines the run as `history_not_inline`, and the binary worker
/// replays it with the reference unchanged.
#[tokio::test]
async fn a_strict_worker_declines_an_offloaded_side_effect_result() {
    let database = TestDatabase::new().await;
    let temp = tempfile::tempdir().unwrap();
    let runtime = database.open().await.unwrap().with_avro_json_workflow_worker_input(true)
        .with_avro_json_workflow_task_responses(true).with_avro_json_strict_workflow_workers(true);
    let app = router(runtime.clone());
    let (strict, _) = register_strict(&app, "w3-offload-strict").await;
    let binary = register_binary(&app, "w3-offload-binary").await;
    start(&app, "w3-offloaded", envelope(Payload::Long(1))).await;
    let (status, answer) = poll(&app, &binary, "workflow", 2).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let task = answer["task"].clone();
    assert_eq!(task["workflow_id"], "w3-offloaded", "{answer}");
    let reference = offloaded(&app, temp.path(), &ValueCodec::new().unwrap().encode(&handler("effect")).unwrap()).await;
    complete(&app, &binary, &task, json!([{"type":"record_side_effect","result":reference},
        {"type":"open_signal_wait","signal_name":"note"}])).await;
    let (status, body) = request(&app, "POST", "/api/workflows/w3-offloaded/signal/note",
        json!({"input":envelope(handler("wake"))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let before = declines(&metrics(&app).await, "history_not_inline");
    let (status, answer) = poll(&app, &strict, "workflow", 1).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(answer["task"].is_null(), "{answer}");
    assert_eq!(declines(&metrics(&app).await, "history_not_inline"), before + 1);
    let (status, answer) = poll(&app, &binary, "workflow", 2).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["task"]["workflow_id"], "w3-offloaded", "{answer}");
    let recorded = answer["task"]["history_events"].as_array().unwrap().iter()
        .find(|event| event["event_type"] == "SideEffectRecorded").expect("side effect").clone();
    assert_eq!(recorded["payload"]["result"], reference, "{recorded}");
    drop(app);
    runtime.close().await;
    database.remove().await;
}
