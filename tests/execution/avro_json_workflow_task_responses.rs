//! Server #1598 W2: `DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED` sends a
//! registration that asks with `avro_json_workflow_task_responses_v1` every
//! payload of a workflow-task response as Avro JSON:
//!
//! - workflow polls and offers, `…/history` pages, compressed pages, and the
//!   workflow poll a completion carries;
//! - continuation v1 history and the v2 `continuation_tail`;
//! - query and update-validation tasks.
//!
//! Each response converts whole or falls back to binary whole. A page over
//! the response bound is shortened instead, and its next token follows. The
//! walker below fails on any binary payload left in a granted response, so a
//! payload added later cannot go unconverted. Every projected page converts
//! back to the exact bytes of the binary page.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use durable_workflow_server::codec::OrderedValue;
use std::collections::BTreeMap;

const FLAG: &str = "avro_json_workflow_task_responses_v1";
/// The base64 of the single-object marker and Value fingerprint.
const FRAME: &str = "wwHioz3/VYAiNw";
const METRIC: &str = "dw_avro_json_workflow_task_fallbacks_total";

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

fn arguments(member: &str) -> Value {
    envelope(Payload::Array(vec![value(member)]))
}

/// Arguments for a handler whose one parameter is an array.
fn handler_arguments(member: &str) -> Value {
    envelope(Payload::Array(vec![Payload::Array(vec![value(member)])]))
}

fn decompressed(page: &Value) -> Value {
    let bytes = STANDARD.decode(page["history_events_compressed"].as_str().unwrap()).unwrap();
    let raw = match page["history_events_encoding"].as_str().unwrap() {
        "gzip" => miniz_oxide::inflate::decompress_to_vec(&bytes[10..bytes.len() - 8]).unwrap(),
        "deflate" => miniz_oxide::inflate::decompress_to_vec(&bytes).unwrap(),
        other => panic!("unexpected encoding {other}"),
    };
    serde_json::from_slice(&raw).unwrap()
}

/// What a response holds outside `server_capabilities` and a carried
/// activity poll: the paths of binary payloads (envelopes or bare frames),
/// and the number of Avro JSON envelopes. Compressed pages are expanded.
#[derive(Default, Debug)]
struct Payloads {
    binary: Vec<String>,
    json: usize,
}

fn payloads(node: &Value, path: &str, found: &mut Payloads) {
    match node {
        Value::Object(fields) => {
            match fields.get("codec").and_then(Value::as_str) {
                Some("avro") => return found.binary.push(path.to_owned()),
                Some("avro-json") => {
                    // Every envelope is a complete Value datum.
                    ValueCodec::new().unwrap().transcode_avro_json(fields["value"].to_string().as_bytes(), usize::MAX)
                        .unwrap_or_else(|error| panic!("{path}: {error:?}"));
                    found.json += 1;
                    return;
                }
                _ => {}
            }
            if fields.contains_key("history_events_compressed") {
                payloads(&decompressed(node), &format!("{path}.history_events_compressed"), found);
            }
            for (key, value) in fields {
                if key != "server_capabilities" && key != "activity_poll" {
                    payloads(value, &format!("{path}.{key}"), found);
                }
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                payloads(item, &format!("{path}.{index}"), found);
            }
        }
        Value::String(text) if text.starts_with(FRAME) => found.binary.push(path.to_owned()),
        _ => {}
    }
}

/// A granted response: no binary payload anywhere, and at least `minimum`
/// Avro JSON payloads.
fn assert_json(response: &Value, minimum: usize, at: &str) -> usize {
    let mut found = Payloads::default();
    payloads(response, "", &mut found);
    assert!(found.binary.is_empty(), "{at}: binary payloads at {:?} in {response}", found.binary);
    assert!(found.json >= minimum, "{at}: {} Avro JSON payloads, expected {minimum}: {response}", found.json);
    found.json
}

/// A response sent binary whole.
fn assert_binary(response: &Value, at: &str) {
    let mut found = Payloads::default();
    payloads(response, "", &mut found);
    assert_eq!(found.json, 0, "{at}: {response}");
    assert!(!found.binary.is_empty(), "{at}: no payload to compare: {response}");
}

/// The response with each Avro JSON envelope converted back to binary.
fn as_binary(node: &Value) -> Value {
    match node {
        Value::Object(fields) if fields.get("codec") == Some(&json!("avro-json")) => json!({"codec":"avro",
            "blob":ValueCodec::new().unwrap().transcode_avro_json(fields["value"].to_string().as_bytes(), usize::MAX).unwrap()}),
        Value::Object(fields) => Value::Object(fields.iter().map(|(key, value)| (key.clone(), as_binary(value))).collect()),
        Value::Array(items) => Value::Array(items.iter().map(as_binary).collect()),
        other => other.clone(),
    }
}

/// A binary response with each payload history stores bare (as an
/// `ActivityFailed` event's `activity.exception.details`) wrapped, as a
/// projected response delivers it.
fn wrapped(node: &Value) -> Value {
    const BARE: [&str; 7] = ["arguments", "result", "output", "payload", "details", "entries", "merged"];
    match node {
        Value::Object(fields) => Value::Object(fields.iter().map(|(key, value)| {
            let value = match value {
                Value::String(text) if text.starts_with(FRAME) && BARE.contains(&key.as_str()) => json!({"codec":"avro","blob":text}),
                other => wrapped(other),
            };
            (key.clone(), value)
        }).collect()),
        Value::Array(items) => Value::Array(items.iter().map(wrapped).collect()),
        other => other.clone(),
    }
}

/// Granted events are the binary events, payload for payload.
fn assert_same_events(granted: &Value, binary: &Value) {
    let (granted, binary) = (as_binary(granted), wrapped(binary));
    let (granted, binary) = (granted.as_array().unwrap(), binary.as_array().unwrap());
    assert_eq!(granted.len(), binary.len());
    for (left, right) in granted.iter().zip(binary) {
        assert_eq!(left, right, "event {}", right["sequence"]);
    }
}

async fn post(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", path, body, "1.20").await
}

/// Marks a request for the same rows with the switch off: the binary twin.
const BINARY_TWIN: &str = "x-test-binary-twin";

/// The router of `runtime`, which also answers marked requests in binary.
fn with_binary_twin(runtime: &Runtime) -> Router {
    let twin = router(runtime.clone().with_avro_json_workflow_task_responses(false));
    let app = router(runtime.clone());
    Router::new().fallback(move |request: Request<Body>| {
        let chosen = if request.headers().contains_key(BINARY_TWIN) { twin.clone() } else { app.clone() };
        async move { chosen.oneshot(request).await.unwrap() }
    })
}

async fn post_binary(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder().method("POST").uri(path)
        .header(BINARY_TWIN, "1")
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-durable-workflow-protocol-version", "1.20")
        .body(Body::from(body.to_string())).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    (status, serde_json::from_slice(&to_bytes(response.into_body(), 16 * 1024 * 1024).await.unwrap()).unwrap())
}

/// `body` with the worker's registration token.
fn with_token(worker: &Worker, mut body: Value) -> Value {
    body["registration_token"] = json!(worker.token);
    body
}

fn parameter() -> Value {
    json!([{"name":"value","position":0,"type":"array","required":true,"variadic":false,"default_available":false,"allows_null":false}])
}

async fn register_worker(app: &Router, id: &str, flags: &[&str]) -> Worker {
    let mut capabilities = vec!["workflow_updates", "query_tasks", "update_validation_tasks", "memo_upserts"];
    capabilities.extend_from_slice(flags);
    let (status, body) = post(app, "/api/worker/register", json!({
        "worker_id":id,"task_queue":id,"runtime":"php",
        "supported_workflow_types":["echo","child"],"supported_activity_types":["act"],"capabilities":capabilities,
        "workflow_command_contracts":{"echo":{"signals":["note"],"signal_contracts":[{"name":"note","parameters":parameter()}],
            "updates":["set"],"update_validators":["set"],"update_contracts":[{"name":"set","parameters":parameter()}],
            "queries":["state"],"query_contracts":[{"name":"state","parameters":[]}]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    Worker { id: id.to_owned(), token: body["registration_token"].as_str().unwrap().to_owned() }
}

async fn start_on(app: &Router, workflow: &str, kind: &str, worker: &Worker) -> Value {
    let (status, body) = request(app, "POST", "/api/workflows", json!({"workflow_id":workflow,"workflow_type":kind,
        "task_queue":worker.id,"input":arguments(&format!("{workflow}-input"))})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

async fn poll_with(app: &Router, worker: &Worker, kind: &str, token: bool, fields: Value) -> Value {
    let mut body = json!({"worker_id":worker.id,"task_queue":worker.id,"timeout_seconds":0});
    for (key, value) in fields.as_object().unwrap() {
        body[key] = value.clone();
    }
    if token {
        body = with_token(worker, body);
    }
    let (status, answer) = post(app, &format!("/api/worker/{kind}-tasks/poll"), body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer
}

/// A granted workflow poll's leased task, checked by the walker.
async fn claim(app: &Router, worker: &Worker, workflow: &str) -> Value {
    let answer = poll_with(app, worker, "workflow", true, json!({})).await;
    assert_eq!(answer["task"]["workflow_id"], workflow, "{answer}");
    assert_json(&answer, 1, &format!("poll for {workflow}"));
    answer["task"].clone()
}

fn task_path(task: &Value, operation: &str) -> String {
    format!("/api/worker/workflow-tasks/{}/{operation}", task["task_id"].as_str().unwrap())
}

async fn complete(app: &Router, worker: &Worker, task: &Value, commands: Value) -> Value {
    let (status, body) = post(app, &task_path(task, "complete"), with_token(worker, completion(task, commands))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recorded"], true, "{body}");
    body
}

fn idle() -> Value {
    json!([{"type":"start_timer","delay_seconds":3600}])
}

async fn signal(app: &Router, workflow: &str, input: Value) {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/signal/note"), json!({"input":input})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

/// Reads every `…/history` page of `task`, granted and binary, from
/// `size`-event pages: each granted page converts back to its binary twin.
async fn history_pages(app: &Router, worker: &Worker, task: &Value, size: i64) -> Vec<Value> {
    let mut token = Value::Null;
    let mut events = Vec::new();
    loop {
        let body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "next_history_page_token":token,"history_page_size":size});
        let (status, granted) = post(app, &task_path(task, "history"), with_token(worker, body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{granted}");
        let payloads = assert_json(&granted, 0, "history page");
        let (status, binary) = post_binary(app, &task_path(task, "history"), body).await;
        assert_eq!(status, StatusCode::OK, "{binary}");
        if payloads > 0 {
            assert_binary(&binary, "history page with the switch off");
        }
        assert_same_events(&granted["history_events"], &binary["history_events"]);
        assert_eq!(granted["next_history_page_token"], binary["next_history_page_token"]);
        events.extend(granted["history_events"].as_array().unwrap().iter().cloned());
        token = granted["next_history_page_token"].clone();
        if token.is_null() {
            return events;
        }
    }
}

async fn metrics(app: &Router) -> String {
    let request = Request::builder().method("GET").uri("/metrics").header("authorization", "Bearer test-token")
        .body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    String::from_utf8(to_bytes(response.into_body(), 4 * 1024 * 1024).await.unwrap().to_vec()).unwrap()
}

fn fallbacks(text: &str, surface: &str, reason: &str) -> u64 {
    let line = format!("{METRIC}{{surface=\"{surface}\",reason=\"{reason}\"}} ");
    text.lines().find_map(|row| row.strip_prefix(&line)).map_or(0, |count| count.parse().unwrap())
}

async fn advertised(app: &Router) -> bool {
    let (status, body) = request(app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["worker_protocol"]["server_capabilities"].get(FLAG).is_some()
}

/// Every surface of one opted-in worker's runs, granted.
async fn every_surface(app: &Router) {
    let worker = register_worker(app, "w2", &[FLAG]).await;
    let main = "w2-main";
    start_on(app, main, "echo", &worker).await;

    // The first turn: start input. It writes a side effect, a memo, two
    // children and two activities.
    let task = claim(app, &worker, main).await;
    let memo = envelope(Payload::Map(BTreeMap::from([("b-key".into(), value("memo-b")), ("a-key".into(), Payload::Long(2))])));
    complete(app, &worker, &task, json!([
        {"type":"record_side_effect","result":envelope(value("side-effect"))},
        {"type":"upsert_memo","entries":memo},
        {"type":"start_child_workflow","workflow_type":"child","workflow_id":"w2-child-ok","arguments":arguments("child-ok")},
        {"type":"start_child_workflow","workflow_type":"child","workflow_id":"w2-child-fail","arguments":arguments("child-fail")},
        {"type":"schedule_activity","activity_type":"act","arguments":arguments("activity-ok")},
        {"type":"schedule_activity","activity_type":"act","arguments":arguments("activity-fail")},
    ])).await;

    // The children: one completes with a result, one fails.
    for _ in 0..2 {
        let answer = poll_with(app, &worker, "workflow", true, json!({})).await;
        assert_json(&answer, 1, "child poll");
        let task = &answer["task"];
        let commands = if task["workflow_id"] == "w2-child-ok" {
            json!([{"type":"complete_workflow","result":envelope(value("child-result"))}])
        } else {
            json!([{"type":"fail_workflow","message":"child failed"}])
        };
        complete(app, &worker, task, commands).await;
    }
    // The parent's turn for its children, then its activities: one fails
    // with details, and the other's completion carries the next turn.
    let task = claim(app, &worker, main).await;
    complete(app, &worker, &task, idle()).await;
    let first = poll_with(app, &worker, "activity", false, json!({})).await["task"].clone();
    let second = poll_with(app, &worker, "activity", false, json!({})).await["task"].clone();
    let (status, body) = post(app, &format!("/api/worker/activity-tasks/{}/fail", second["task_id"].as_str().unwrap()),
        json!({"lease_owner":worker.id,"activity_attempt_id":second["activity_attempt_id"],"failure":{"type":"RuntimeException",
            "message":"asked to fail","non_retryable":true,"details":envelope(value("failure-details"))}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = claim(app, &worker, main).await;
    complete(app, &worker, &task, idle()).await;
    let (status, carried) = post(app, &format!("/api/worker/activity-tasks/{}/complete", first["task_id"].as_str().unwrap()),
        with_token(&worker, json!({"lease_owner":worker.id,"activity_attempt_id":first["activity_attempt_id"],
            "result":envelope(value("activity-result")),
            "workflow_poll":{"worker_id":worker.id,"task_queue":worker.id,"poll_request_id":"w2-carried","timeout_seconds":0}}))).await;
    assert_eq!(status, StatusCode::OK, "{carried}");
    let task = carried["workflow_poll"]["answer"]["task"].clone();
    assert_eq!(task["workflow_id"], main, "{carried}");
    assert_json(&carried, 1, "activity completion's carried poll");
    complete(app, &worker, &task, idle()).await;

    // A signal, then an update through its validator.
    signal(app, main, handler_arguments("signal")).await;
    let task = claim(app, &worker, main).await;
    complete(app, &worker, &task, idle()).await;
    let update = {
        let app = app.clone();
        tokio::spawn(async move {
            request(&app, "POST", &format!("/api/workflows/{main}/update/set"),
                json!({"input":handler_arguments("update"),"wait_for":"accepted","request_id":"w2-update"})).await
        })
    };
    let validation = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let answer = poll_with(app, &worker, "update-validation", true, json!({})).await;
            if answer["task"].is_object() {
                break answer;
            }
            assert!(!update.is_finished(), "the update ended before it was validated");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("the validation is offered");
    assert_json(&validation, 2, "update validation");
    // The legacy bundle copy of the history is omitted from a projected task.
    assert!(validation["task"].get("history_export").is_none(), "{validation}");
    let (status, body) = post(app, &format!("/api/worker/update-validation-tasks/{}/approve",
        validation["task"]["update_validation_task_id"].as_str().unwrap()), json!({"lease_owner":worker.id,
            "update_validation_attempt":validation["task"]["update_validation_attempt"]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, accepted) = update.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let task = claim(app, &worker, main).await;
    complete(app, &worker, &task, json!([{"type":"complete_update","update_id":accepted["update_id"],
        "result":envelope(value("update-result"))}])).await;

    // A query task.
    let run = task["run_id"].as_str().unwrap().to_owned();
    let query_run = run.clone();
    let waiting = {
        let app = app.clone();
        tokio::spawn(async move {
            request(&app, "POST", &format!("/api/workflows/{main}/runs/{query_run}/query/state"), json!({"input":envelope(Payload::Array(vec![]))})).await
        })
    };
    let query = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let answer = poll_with(app, &worker, "query", true, json!({})).await;
            if answer["task"].is_object() {
                break answer;
            }
            assert!(!waiting.is_finished(), "the query ended before it was offered");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("the query is offered");
    assert_json(&query, 2, "query task");
    let (status, body) = post(app, &format!("/api/worker/query-tasks/{}/complete", query["task"]["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":worker.id,"query_task_attempt":query["task"]["query_task_attempt"],
            "result_envelope":envelope(value("query-result"))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(waiting.await.unwrap().0, StatusCode::OK);

    // Sixty signals: a compressed page, and `…/history` pages, each the
    // granted twin of its binary page.
    for index in 0..60 {
        signal(app, main, handler_arguments(&format!("signal-{index}"))).await;
    }
    let answer = poll_with(app, &worker, "workflow", true, json!({"history_page_size":100,"accept_history_encoding":"gzip"})).await;
    assert_eq!(answer["task"]["history_events_encoding"], "gzip", "{answer}");
    assert_json(&answer, 60, "compressed page");
    let task = answer["task"].clone();
    let events = history_pages(app, &worker, &task, 7).await;
    let types: Vec<&str> = events.iter().map(|event| event["event_type"].as_str().unwrap()).collect();
    for kind in ["WorkflowStarted", "SideEffectRecorded", "MemoUpserted", "ChildRunCompleted", "ChildRunFailed",
        "ActivityCompleted", "ActivityFailed", "SignalReceived", "UpdateAccepted", "UpdateCompleted"]
    {
        assert!(types.contains(&kind), "{kind} in {types:?}");
    }
    // Continue-as-new: the next run's input. The signal-laden run would
    // apply each pending signal before it continued, so a fresh run does.
    let cont = "w2-continuation";
    start_on(app, cont, "echo", &worker).await;
    let task = claim(app, &worker, cont).await;
    let first_run = task["run_id"].clone();
    complete(app, &worker, &task, json!([{"type":"continue_as_new","arguments":arguments("continued")}])).await;
    let task = claim(app, &worker, cont).await;
    assert_ne!(task["run_id"], first_run, "the continued run");
    complete(app, &worker, &task, json!([{"type":"schedule_activity","activity_type":"act","arguments":arguments("v1")}])).await;

    // Continuation v1: the history an activity worker reads, and the
    // completion carrying the next poll.
    let activity = poll_with(app, &worker, "activity", false, json!({})).await["task"].clone();
    let path = format!("/api/worker/activity-tasks/{}/continuation/history", activity["task_id"].as_str().unwrap());
    let body = json!({"lease_owner":worker.id,"activity_attempt_id":activity["activity_attempt_id"]});
    let (status, history) = post(app, &path, with_token(&worker, body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["continuation"]["eligible"], true, "{history}");
    assert_json(&history, 2, "continuation history");
    let (_, binary) = post_binary(app, &path, body).await;
    assert_same_events(&history["history_events"], &binary["history_events"]);
    assert_eq!(as_binary(&history["arguments"]), binary["arguments"]);
    let (status, done) = post(app, &format!("/api/worker/activity-tasks/{}/continuation/complete", activity["task_id"].as_str().unwrap()),
        with_token(&worker, json!({"lease_owner":worker.id,"activity_attempt_id":activity["activity_attempt_id"],
            "result":envelope(value("v1-result")),
            "workflow_poll":{"worker_id":worker.id,"task_queue":worker.id,"poll_request_id":"w2-v1","timeout_seconds":0},
            "continuation":{"version":1,"history_through_sequence":history["history_through_sequence"],
                "history_last_event_id":history["history_last_event_id"],
                "commands":[{"type":"complete_workflow","result":envelope(value("final"))}]}}))).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["continuation"]["outcome"], "accepted", "{done}");
    assert_json(&done, 0, "continuation completion");
}

/// The v2 continuation tail, from a sticky worker's cache.
async fn continuation_tail(app: &Router) {
    let id = "w2-v2";
    let entry = json!({"supported":true,"minimum_protocol_version":"1.18"});
    let (status, body) = post(app, "/api/worker/register", json!({"worker_id":id,"task_queue":id,"runtime":"php",
        "build_id":"build-1","supported_workflow_types":["echo"],"supported_activity_types":["act"],
        "capabilities":["sticky_execution","sticky_history_suffix",FLAG],
        "capability_manifest":{"local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},"sticky_execution":entry,
            "sticky_history_suffix":{"supported":true,"minimum_protocol_version":"1.18","version":1}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let worker = Worker { id: id.to_owned(), token: body["registration_token"].as_str().unwrap().to_owned() };
    start_on(app, "w2-v2-run", "echo", &worker).await;
    let task = claim(app, &worker, "w2-v2-run").await;
    let sticky = |task: &Value, through: &Value| json!({"worker_id":task["lease_owner"],"workflow_id":task["workflow_id"],
        "run_id":task["run_id"],"build_id":"build-1","ttl_seconds":300,"history_last_sequence":through});
    let poll = |id: &str| json!({"worker_id":worker.id,"task_queue":worker.id,"poll_request_id":id,"timeout_seconds":0});
    let mut body = completion(&task, json!([{"type":"record_side_effect","result":envelope(value("v2-side-effect"))},
        {"type":"schedule_activity","activity_type":"act","arguments":arguments("v2")}]));
    body["sticky_cache"] = sticky(&task, &task["history_last_sequence"]);
    body["activity_poll"] = poll("w2-v2-seed");
    body["continuation_tail"] = json!({"version":2});
    let (status, seeded) = post(app, &task_path(&task, "complete"), with_token(&worker, body)).await;
    assert_eq!(status, StatusCode::OK, "{seeded}");
    assert!(seeded["continuation_tail"]["history_events"].is_array(), "{seeded}");
    assert_json(&seeded, 1, "continuation tail");
    // The carried activity poll is not a workflow-task response.
    assert_eq!(seeded["activity_poll"]["answer"]["task"]["arguments"]["codec"], "avro", "{seeded}");
}

/// Workers and requests that are not granted get binary.
async fn not_granted(app: &Router) {
    let opted = register_worker(app, "w2-opted", &[FLAG]).await;
    let plain = register_worker(app, "w2-plain", &[]).await;
    for (worker, workflow) in [(&opted, "w2-no-token"), (&plain, "w2-plain-run"), (&opted, "w2-stale")] {
        start_on(app, workflow, "echo", worker).await;
    }
    let before = metrics(app).await;
    // No token: binary, and not a fallback.
    let answer = poll_with(app, &opted, "workflow", false, json!({})).await;
    assert_binary(&answer, "no token");
    // Not opted in: binary, counted.
    let answer = poll_with(app, &plain, "workflow", true, json!({})).await;
    assert_binary(&answer, "not opted in");
    // A replaced registration's token: binary, counted.
    let stale = opted.clone();
    let renewed = register_worker(app, "w2-opted", &[FLAG]).await;
    assert_ne!(renewed.token, stale.token);
    let answer = poll_with(app, &stale, "workflow", true, json!({})).await;
    assert!(answer["task"].is_object() || answer["reason"].is_string(), "{answer}");
    if answer["task"].is_object() {
        assert_binary(&answer, "stale token");
    }
    let after = metrics(app).await;
    let counted = fallbacks(&after, "workflow_poll", "authority") - fallbacks(&before, "workflow_poll", "authority");
    assert!(counted >= 1, "{after}");
    // The renewed token is granted again.
    let answer = poll_with(app, &renewed, "workflow", true, json!({})).await;
    if answer["task"].is_object() {
        assert_json(&answer, 1, "renewed token");
    }
}

/// A page over the response bound is read again shorter, and its token
/// continues where it stopped.
async fn shortened_pages(app: &Router) {
    let worker = register_worker(app, "w2-big", &[FLAG]).await;
    let workflow = "w2-big-run";
    start_on(app, workflow, "echo", &worker).await;
    let task = claim(app, &worker, workflow).await;
    complete(app, &worker, &task, json!([{"type":"open_signal_wait","signal_name":"note"}])).await;
    // Four signals of about 600 KB of Avro JSON each: more than the 2 MiB
    // response bound together, well under it apart.
    for index in 0..4 {
        signal(app, workflow, envelope(Payload::Array(vec![Payload::Array(vec![
            Payload::String(format!("{index}").repeat(600_000))])]))).await;
    }
    let (status, body) = request(app, "POST", "/api/worker/heartbeat", json!({"worker_id":worker.id})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer = poll_with(app, &worker, "workflow", true, json!({"history_page_size":50})).await;
    let task = answer["task"].clone();
    assert_json(&answer, 4, "shortened first page");
    assert!(serde_json::to_vec(&answer).unwrap().len() <= 2 * 1024 * 1024);
    let first = task["history_events"].as_array().unwrap().len() as i64;
    let total = task["total_history_events"].as_i64().unwrap_or_else(|| task["history_last_sequence"].as_i64().unwrap_or(0));
    assert!(task["next_history_page_token"].is_string(), "the shortened page continues: {first} events");
    let mut events: Vec<Value> = task["history_events"].as_array().unwrap().clone();
    let mut token = task["next_history_page_token"].clone();
    while token.is_string() {
        // Only a worker heard from lately gets JSON, and only JSON pages are cut.
        let (status, beat) = request(app, "POST", "/api/worker/heartbeat", json!({"worker_id":worker.id})).await;
        assert_eq!(status, StatusCode::OK, "{beat}");
        let body = with_token(&worker, json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "next_history_page_token":token,"history_page_size":50}));
        let (status, page) = post(app, &task_path(&task, "history"), body).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(serde_json::to_vec(&page).unwrap().len() <= 2 * 1024 * 1024);
        assert_json(&page, 1, "following page");
        events.extend(page["history_events"].as_array().unwrap().iter().cloned());
        token = page["next_history_page_token"].clone();
    }
    let sequences: Vec<i64> = events.iter().map(|event| event["sequence"].as_i64().unwrap()).collect();
    assert_eq!(sequences, (1..=sequences.len() as i64).collect::<Vec<_>>());
    if total > 0 {
        assert_eq!(sequences.len() as i64, total);
    }
    // The binary history, read with the switch off in pages small enough for
    // the test client, is the same.
    let mut binary = Vec::new();
    let mut token = Value::Null;
    loop {
        let mut body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "history_page_size":2});
        if token.is_string() {
            body["next_history_page_token"] = token.clone();
        }
        let (status, page) = post_binary(app, &task_path(&task, "history"), body).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let mut found = Payloads::default();
        payloads(&page, "", &mut found);
        assert_eq!(found.json, 0, "binary twin page: {page}");
        binary.extend(page["history_events"].as_array().unwrap().iter().cloned());
        token = page["next_history_page_token"].clone();
        if !token.is_string() {
            break;
        }
    }
    assert_same_events(&json!(events), &json!(binary));
}

#[tokio::test]
async fn avro_json_workflow_task_responses_reach_every_surface_or_fall_back_whole() {
    let database = TestDatabase::new().await;

    // Off: no descriptor, and an opted-in worker's token changes nothing.
    let runtime = database.open().await.unwrap().with_avro_json_workflow_worker_input(true);
    let app = router(runtime.clone());
    assert!(!advertised(&app).await);
    let worker = register_worker(&app, "w2-off", &[FLAG]).await;
    start_on(&app, "w2-off-run", "echo", &worker).await;
    let answer = poll_with(&app, &worker, "workflow", true, json!({})).await;
    assert_binary(&answer, "switch off");
    assert!(answer["server_capabilities"].get(FLAG).is_none(), "{answer}");
    assert!(!metrics(&app).await.contains(METRIC));
    // Under the `none` driver the switch grants nothing.
    let anonymous = router(runtime.clone().with_avro_json_workflow_task_responses(true).with_auth_options(true, false));
    assert!(!advertised(&anonymous).await);
    drop((app, anonymous));
    runtime.close().await;

    let runtime = database.open().await.unwrap().with_avro_json_workflow_worker_input(true)
        .with_avro_json_workflow_task_responses(true);
    let app = with_binary_twin(&runtime);
    assert!(advertised(&app).await);
    // The task the switched-off poll leased is granted on its next page.
    let pending = answer["task"].clone();
    let body = json!({"lease_owner":pending["lease_owner"],"workflow_task_attempt":pending["workflow_task_attempt"],
        "next_history_page_token":null,"registration_token":worker.token});
    let (status, page) = post(&app, &task_path(&pending, "history"), body).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_json(&page, 1, "after the switch turns on");
    assert_eq!(page["server_capabilities"][FLAG], json!({"supported":true,"version":1}), "{page}");

    every_surface(&app).await;
    continuation_tail(&app).await;
    not_granted(&app).await;
    shortened_pages(&app).await;
    drop(app);
    runtime.close().await;

    // Rollback: the same rows, the switch off again.
    let runtime = database.open().await.unwrap().with_avro_json_workflow_worker_input(true);
    let app = router(runtime.clone());
    assert!(!advertised(&app).await);
    let worker = register_worker(&app, "w2-rollback", &[FLAG]).await;
    start_on(&app, "w2-rollback-run", "echo", &worker).await;
    assert_binary(&poll_with(&app, &worker, "workflow", true, json!({})).await, "after rollback");
    drop(app);
    runtime.close().await;
    database.remove().await;
}

/// Server #1794: the map-order promise, named by its own flag and descriptor.
const FLAG_V2: &str = "avro_json_workflow_task_responses_v2";

/// `{"b":1,"a":2}` as its writer wrote it, out of key order.
fn unsorted() -> OrderedValue {
    OrderedValue::Map(vec![("b".into(), OrderedValue::Long(1)), ("a".into(), OrderedValue::Long(2))])
}

/// The Avro JSON datum of [`unsorted`], members in the same order.
fn unsorted_datum() -> Value {
    let long = |number: i64| json!({"value":{"durable_workflow.protocol.LongValue":{"long":number}}});
    let mut entries = serde_json::Map::new();
    entries.insert("b".into(), long(1));
    entries.insert("a".into(), long(2));
    json!({"value":{"durable_workflow.protocol.MapValue":{"entries":entries}}})
}

/// Every map's member names, in order, in each Avro JSON envelope of a
/// response, and every binary blob (envelope or bare frame) of a response.
fn map_orders(node: &Value, orders: &mut Vec<Vec<String>>) {
    match node {
        Value::Object(fields) => {
            if let Some(entries) = fields.get("durable_workflow.protocol.MapValue").and_then(|map| map["entries"].as_object()) {
                orders.push(entries.keys().cloned().collect());
            }
            fields.values().for_each(|value| map_orders(value, orders));
        }
        Value::Array(items) => items.iter().for_each(|item| map_orders(item, orders)),
        _ => {}
    }
}

fn blobs(node: &Value, found: &mut Vec<String>) {
    match node {
        Value::Object(fields) if fields.get("codec") == Some(&json!("avro")) => {
            found.extend(fields.get("blob").and_then(Value::as_str).map(str::to_owned));
        }
        Value::Object(fields) => fields.values().for_each(|value| blobs(value, found)),
        Value::Array(items) => items.iter().for_each(|item| blobs(item, found)),
        Value::String(text) if text.starts_with(FRAME) => found.push(text.clone()),
        _ => {}
    }
}

/// A run whose history holds `{"b":1,"a":2}` from four writers: a side
/// effect and an activity result written as binary, a local-activity result
/// written as Avro JSON (W1), and a keyed signal written as Avro JSON by a
/// client. Returns the worker and the run's ID.
async fn unsorted_history(app: &Router, id: &str, flag: &str) -> (Worker, Value) {
    let codec = ValueCodec::new().unwrap();
    let stored = codec.encode_ordered_value(&unsorted()).unwrap();
    let worker = register_worker(app, id, &[flag, "local_activities"]).await;
    let run = start_on(app, id, "echo", &worker).await["run_id"].clone();
    let task = claim(app, &worker, id).await;
    complete(app, &worker, &task, json!([
        {"type":"record_side_effect","result":{"codec":"avro","blob":stored}},
        {"type":"record_local_activity","activity_type":"local.echo","arguments":envelope(Payload::Array(vec![])),
            "result":{"codec":"avro-json","value":unsorted_datum()},"outcome":"completed",
            "attempts":[{"attempt_id":format!("{id}-local"),"attempt_number":1,"outcome":"completed","duration_ms":5}]},
        {"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))},
    ])).await;
    let activity = poll_with(app, &worker, "activity", false, json!({})).await["task"].clone();
    let (status, body) = post(app, &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
        json!({"lease_owner":worker.id,"activity_attempt_id":activity["activity_attempt_id"],
            "result":{"codec":"avro","blob":stored}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = claim(app, &worker, id).await;
    complete(app, &worker, &task, idle()).await;
    let datum = json!({"value":{"durable_workflow.protocol.ArrayValue":{"items":[
        {"value":{"durable_workflow.protocol.ArrayValue":{"items":[unsorted_datum()]}}}]}}});
    let (status, body) = request(app, "POST", &format!("/api/workflows/{id}/signal/note"),
        json!({"request_id":format!("{id}-signal"),"input":{"codec":"avro-json","value":datum}})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    (worker, run)
}

/// The run's whole history as a binary worker reads it: each `{"b":1,"a":2}`
/// writer's payload is stored in its writer's order.
async fn assert_stored_in_writer_order(app: &Router, id: &str, run: &Value) {
    let codec = ValueCodec::new().unwrap();
    let stored = codec.encode_ordered_value(&unsorted()).unwrap();
    let signal = codec.encode_ordered_value(&OrderedValue::Array(vec![OrderedValue::Array(vec![unsorted()])])).unwrap();
    let history = run_history(app, &json!(id), run).await;
    let mut found = Vec::new();
    blobs(&history, &mut found);
    let count = |blob: &str| found.iter().filter(|stored| *stored == blob).count();
    assert!(count(&stored) >= 3, "side effect, local activity and activity results stored as written: {history}");
    assert!(count(&signal) >= 1, "the signal stored as written: {history}");
    let sorted = codec.encode(&codec.decode(&stored).unwrap()).unwrap();
    assert_ne!(sorted, stored);
    assert_eq!(count(&sorted), 0, "nothing sorted: {history}");
}

/// A granted workflow poll for `id`'s next task, after a binary signal wakes
/// it: every map is in stored order, and every page converts back to the
/// exact bytes a binary worker reads.
async fn assert_projected_in_stored_order(app: &Router, worker: &Worker, id: &str, wake: &str) {
    signal(app, id, handler_arguments(wake)).await;
    let answer = poll_with(app, worker, "workflow", true, json!({})).await;
    assert_eq!(answer["task"]["workflow_id"], id, "{answer}");
    assert_json(&answer, 5, "stored-order poll");
    let mut orders = Vec::new();
    map_orders(&answer, &mut orders);
    let unsorted = orders.iter().filter(|order| *order == &["b", "a"]).count();
    assert!(unsorted >= 4, "side effect, local activity, activity result and signal in stored order: {orders:?}");
    assert!(!orders.iter().any(|order| order == &["a", "b"]), "no map sorted: {orders:?}");
    let task = answer["task"].clone();
    let events = history_pages(app, worker, &task, 3).await;
    let mut paged = Vec::new();
    map_orders(&json!(events), &mut paged);
    assert!(paged.iter().filter(|order| *order == &["b", "a"]).count() >= 4, "{paged:?}");
    complete(app, worker, &task, idle()).await;
}

#[tokio::test]
async fn avro_json_workflow_task_responses_project_maps_in_stored_order() {
    let database = TestDatabase::new().await;
    let rows = &database;
    let open = |responses: bool| async move {
        rows.open().await.unwrap().with_avro_json_workflow_worker_input(true).with_avro_json_signal_input(true)
            .with_avro_json_workflow_task_responses(responses)
    };

    // On: both descriptors. A worker that lists either flag gets the same
    // projection, every map in its stored order.
    let runtime = open(true).await;
    let app = with_binary_twin(&runtime);
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    let capabilities = &info["worker_protocol"]["server_capabilities"];
    assert_eq!(capabilities[FLAG], json!({"supported":true,"version":1}), "{info}");
    assert_eq!(capabilities[FLAG_V2], json!({"supported":true,"version":2}), "{info}");
    let current = unsorted_history(&app, "w2-order", FLAG_V2).await;
    let legacy = unsorted_history(&app, "w2-order-v1", FLAG).await;
    let runs = [(&current.0, "w2-order", &current.1), (&legacy.0, "w2-order-v1", &legacy.1)];
    for (worker, id, run) in runs {
        assert_stored_in_writer_order(&app, id, run).await;
        assert_projected_in_stored_order(&app, worker, id, "on").await;
    }
    drop(app);
    runtime.close().await;

    // Rollback: the same rows, the switch off. No descriptor, every
    // response binary, and the stored bytes are the writers'.
    let runtime = open(false).await;
    let app = router(runtime.clone());
    assert!(!advertised(&app).await);
    let (_, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert!(info["worker_protocol"]["server_capabilities"].get(FLAG_V2).is_none(), "{info}");
    for (worker, id, run) in runs {
        signal(&app, id, handler_arguments("off")).await;
        let answer = poll_with(&app, worker, "workflow", true, json!({})).await;
        assert_eq!(answer["task"]["workflow_id"], id, "{answer}");
        assert_binary(&answer, "after rollback");
        let stored = ValueCodec::new().unwrap().encode_ordered_value(&unsorted()).unwrap();
        let mut found = Vec::new();
        blobs(&answer, &mut found);
        assert!(found.iter().filter(|blob| **blob == stored).count() >= 3, "{answer}");
        complete(&app, worker, &answer["task"], idle()).await;
        assert_stored_in_writer_order(&app, id, run).await;
    }
    drop(app);
    runtime.close().await;

    // On again: the same order.
    let runtime = open(true).await;
    let app = with_binary_twin(&runtime);
    for (worker, id, _) in runs {
        assert_projected_in_stored_order(&app, worker, id, "on-again").await;
    }
    drop(app);
    runtime.close().await;
    database.remove().await;
}

/// Server #1802: a side effect a worker without payload protection recorded
/// by reference. The reference stays a reference, so a granted worker's next
/// response falls back to binary whole, counted as `not_inline`, and
/// carries the reference unchanged for the worker to fetch.
#[tokio::test]
async fn an_offloaded_side_effect_result_falls_back_whole() {
    let database = TestDatabase::new().await;
    let temp = tempfile::tempdir().unwrap();
    let runtime = database.open().await.unwrap().with_avro_json_workflow_worker_input(true)
        .with_avro_json_workflow_task_responses(true);
    let app = router(runtime.clone());
    let worker = register_worker(&app, "w2-offloaded", &[FLAG]).await;
    start_on(&app, "w2-offloaded-run", "echo", &worker).await;
    let task = claim(&app, &worker, "w2-offloaded-run").await;
    let reference = offloaded(&app, temp.path(), &ValueCodec::new().unwrap().encode(&value("effect")).unwrap()).await;
    complete(&app, &worker, &task, json!([{"type":"record_side_effect","result":reference},
        {"type":"open_signal_wait","signal_name":"note"}])).await;
    signal(&app, "w2-offloaded-run", arguments("wake")).await;
    let before = fallbacks(&metrics(&app).await, "workflow_poll", "not_inline");
    let answer = poll_with(&app, &worker, "workflow", true, json!({})).await;
    assert_eq!(answer["task"]["workflow_id"], "w2-offloaded-run", "{answer}");
    assert_binary(&answer, "offloaded side effect");
    let events = &answer["task"]["history_events"];
    let recorded = events.as_array().unwrap().iter().find(|event| event["event_type"] == "SideEffectRecorded").expect("side effect");
    assert_eq!(recorded["payload"]["result"], reference, "{recorded}");
    assert_eq!(fallbacks(&metrics(&app).await, "workflow_poll", "not_inline"), before + 1);
    drop(app);
    runtime.close().await;
    database.remove().await;
}
