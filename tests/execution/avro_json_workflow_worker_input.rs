//! Server #1598 W1: `DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED` admits Avro
//! JSON in every payload member a workflow worker writes:
//!
//! - each `command_payloads::FIELDS` member on workflow-task completion and
//!   the cancellation-scope checkpoint;
//! - the activity continuation's `result` and commands, v1 and v2;
//! - the query completion's `result_envelope`.
//!
//! It defaults off and refuses the `none` driver before any conversion. One
//! run is driven twice through every member, once in Avro JSON and once in
//! binary with every map written in the same order, and the two store the
//! same payload bytes: the writer's map order (Server #1794). Malformed, oversized
//! and repeated-member input is refused with no write, request digests are
//! taken after conversion, and the switch rolls back on the same rows.
use super::*;
use durable_workflow_server::codec::OrderedValue;
use std::collections::BTreeMap;

const CAPABILITY: &str = "avro_json_workflow_worker_input_v1";
/// The base64 of the single-object marker and Value fingerprint.
const FRAME: &str = "wwHioz3/VYAiNw";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Json,
    Binary,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Binary => "binary",
        }
    }
}

/// The Avro JSON datum for a value. `reverse` writes every map's entries in
/// reverse key order, which the conversion keeps.
fn datum(value: &Payload, reverse: bool) -> Value {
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
        Payload::Array(items) => branch("ArrayValue", "items", Value::Array(items.iter().map(|item| datum(item, reverse)).collect())),
        Payload::Map(entries) => {
            let mut object = serde_json::Map::new();
            let ordered: Vec<_> = if reverse { entries.iter().rev().collect() } else { entries.iter().collect() };
            for (key, item) in ordered {
                object.insert(key.clone(), datum(item, reverse));
            }
            branch("MapValue", "entries", Value::Object(object))
        }
    }
}

/// A value with every map's entries in reverse key order.
fn reversed(value: &Payload) -> OrderedValue {
    match value {
        Payload::Null => OrderedValue::Null,
        Payload::Boolean(flag) => OrderedValue::Boolean(*flag),
        Payload::Long(number) => OrderedValue::Long(*number),
        Payload::Double(number) => OrderedValue::Double(*number),
        Payload::Bytes(bytes) => OrderedValue::Bytes(bytes.clone()),
        Payload::String(text) => OrderedValue::String(text.clone()),
        Payload::Array(items) => OrderedValue::Array(items.iter().map(reversed).collect()),
        Payload::Map(entries) => OrderedValue::Map(entries.iter().rev().map(|(key, item)| (key.clone(), reversed(item))).collect()),
    }
}

/// The binary blob a binary worker writes with its maps in reverse key
/// order, the order the Avro JSON worker sends its members in.
fn stored(value: &Payload) -> String {
    ValueCodec::new().unwrap().encode_ordered_value(&reversed(value)).unwrap()
}

/// A payload member in the mode's encoding.
fn payload(mode: Mode, value: &Payload) -> Value {
    match mode {
        Mode::Json => json!({"codec": "avro-json", "value": datum(value, true)}),
        Mode::Binary => json!({"codec": "avro", "blob": stored(value)}),
    }
}

/// A distinct, map-bearing value for each member, so a member stored in the
/// wrong place or in another encoding shows up in the comparison.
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

fn arguments(member: &str) -> Payload {
    Payload::Array(vec![value(member)])
}

async fn post(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", path, body, "1.20").await
}

/// A request whose raw text keeps the caller's members, including repeated
/// ones.
async fn post_raw(app: &Router, path: &str, body: String) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-namespace", "default")
        .header("x-durable-workflow-protocol-version", "1.20")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn signal_parameter() -> Value {
    json!([{"name":"value","position":0,"type":"array","required":true,"variadic":false,"default_available":false,"allows_null":false}])
}

async fn register_worker(app: &Router, worker: &str) {
    let (status, body) = post(app, "/api/worker/register", json!({
        "worker_id":worker,"task_queue":worker,"runtime":"php",
        "supported_workflow_types":["echo","child","target"],"supported_activity_types":["act"],
        "capabilities":["local_activities","workflow_updates","query_tasks","cooperative_cancellation","memo_upserts"],
        "workflow_command_contracts":{
            "echo":{"signals":[],"signal_contracts":[],"updates":["set"],"update_validators":[],
                "update_contracts":[{"name":"set","parameters":signal_parameter()}],
                "queries":["state"],"query_contracts":[{"name":"state","parameters":[]}]},
            "target":{"signals":["poke"],"signal_contracts":[{"name":"poke","parameters":signal_parameter()}]}
        }})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn start_on(app: &Router, workflow: &str, kind: &str, queue: &str) -> Value {
    let (status, body) = request(app, "POST", "/api/workflows", json!({"workflow_id":workflow,"workflow_type":kind,
        "task_queue":queue,"input":envelope(Payload::Array(vec![Payload::Long(1)]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

async fn claim(app: &Router, worker: &str, kind: &str) -> Value {
    let (status, body) = post(app, &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id":worker,"task_queue":worker,"timeout_seconds":0})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

async fn claim_workflow(app: &Router, worker: &str, workflow: &str) -> Value {
    let task = claim(app, worker, "workflow").await;
    assert_eq!(task["workflow_id"], workflow, "{task}");
    task
}

fn task_path(task: &Value, operation: &str) -> String {
    format!("/api/worker/workflow-tasks/{}/{operation}", task["task_id"].as_str().unwrap())
}

/// A turn that only waits.
fn idle() -> Value {
    json!([{"type":"start_timer","delay_seconds":3600}])
}

async fn complete(app: &Router, task: &Value, commands: Value) -> Value {
    let (status, body) = post(app, &task_path(task, "complete"), completion(task, commands)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recorded"], true, "{body}");
    body
}

/// Every stored Avro blob of a run's history export, in export order: each
/// payload a worker wrote, and every record the server built around one.
async fn stored_blobs(app: &Router, workflow: &str, run: &Value) -> Vec<String> {
    let (status, export) = request(app, "GET", &format!("/api/workflows/{workflow}/runs/{}/history/export",
        run.as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{export}");
    assert!(!export.to_string().contains("avro-json"), "{export}");
    fn collect(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::String(text) if text.starts_with(FRAME) => out.push(text.clone()),
            Value::Array(items) => items.iter().for_each(|item| collect(item, out)),
            Value::Object(fields) => fields.values().for_each(|item| collect(item, out)),
            _ => {}
        }
    }
    let mut blobs = Vec::new();
    for (section, value) in export.as_object().unwrap() {
        // Integrity digests cover row identities, which differ per run.
        if section != "integrity" {
            collect(value, &mut blobs);
        }
    }
    blobs
}

/// The blobs of one run, with the members this scenario wrote marked by name.
struct Stored {
    blobs: Vec<String>,
}

/// Drives one workflow through every workflow-worker write member in `mode`
/// and returns the stored blobs of each run it touched, plus the query
/// caller's answer.
async fn scenario(app: &Router, mode: Mode) -> (Vec<Stored>, Value) {
    let worker = format!("w1-{}", mode.name());
    let (main, target) = (format!("{worker}-main"), format!("{worker}-target"));
    register_worker(app, &worker).await;

    // The signal target waits for `poke`.
    let target_run = start_on(app, &target, "target", &worker).await;
    let task = claim_workflow(app, &worker, &target).await;
    complete(app, &task, json!([{"type":"open_signal_wait","signal_name":"poke"}])).await;

    // Turn 1: a checkpointed side effect, then a side effect, a memo, a
    // local activity, an external signal, a child and an activity, each
    // with an Avro JSON payload.
    let main_run = start_on(app, &main, "echo", &worker).await;
    let task = claim_workflow(app, &worker, &main).await;
    let (status, receipt) = post(app, &task_path(&task, "cancellation-scopes/checkpoint"), json!({
        "lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
        "checkpoint_id":"prefix","start_sequence":1,
        "commands":[{"type":"record_side_effect","result":payload(mode, &value("checkpoint-side-effect"))}]})).await;
    assert_eq!((status, &receipt["checkpointed"]), (StatusCode::OK, &json!(true)), "{receipt}");
    let memo = Payload::Map(BTreeMap::from([("b-key".into(), value("memo-b")), ("a-key".into(), Payload::Long(2))]));
    complete(app, &task, json!([
        {"type":"record_side_effect","result":payload(mode, &value("side-effect"))},
        {"type":"upsert_memo","entries":payload(mode, &memo)},
        {"type":"record_local_activity","activity_type":"local.echo","arguments":payload(mode, &arguments("local-arguments")),
            "result":payload(mode, &value("local-result")),"outcome":"completed",
            "attempts":[{"attempt_id":"l-1","attempt_number":1,"outcome":"completed","duration_ms":5}]},
        {"type":"signal_external_workflow","workflow_id":target,"signal_name":"poke","arguments":payload(mode, &arguments("signal"))},
        {"type":"start_child_workflow","workflow_type":"child","workflow_id":format!("{main}-child"),
            "arguments":payload(mode, &arguments("child-arguments"))},
        {"type":"schedule_activity","activity_type":"act","arguments":payload(mode, &arguments("activity-arguments"))},
    ])).await;

    // Drain the other runs' turns and the main run's wake-ups: the target
    // completes on its signal, the child completes, the main run waits.
    let child = format!("{main}-child");
    let mut child_run = Value::Null;
    for _ in 0..8 {
        let task = claim(app, &worker, "workflow").await;
        if task.is_null() {
            break;
        }
        let commands = match task["workflow_id"].as_str().unwrap() {
            id if id == target => json!([{"type":"complete_workflow","result":payload(mode, &value("target-result"))}]),
            id if id == child => {
                child_run = task["run_id"].clone();
                json!([{"type":"complete_workflow","result":payload(mode, &value("child-result"))}])
            }
            _ => idle(),
        };
        complete(app, &task, commands).await;
    }
    assert!(child_run.is_string(), "the child ran");

    // Continuation v1: the activity result and a scheduled activity.
    let activity = claim(app, &worker, "activity").await;
    assert!(activity.is_object(), "the activity is leased");
    let path = format!("/api/worker/activity-tasks/{}/continuation/history", activity["task_id"].as_str().unwrap());
    let (status, history) = post(app, &path, json!({"lease_owner":worker,"activity_attempt_id":activity["activity_attempt_id"]})).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["continuation"]["eligible"], true, "{history}");
    let body = json!({"lease_owner":worker,"activity_attempt_id":activity["activity_attempt_id"],
        "result":payload(mode, &value("activity-result")),
        "workflow_poll":{"worker_id":worker,"task_queue":worker,"poll_request_id":format!("{worker}-v1"),"timeout_seconds":0},
        "continuation":{"version":1,"history_through_sequence":history["history_through_sequence"],
            "history_last_event_id":history["history_last_event_id"],
            "commands":[{"type":"schedule_activity","activity_type":"act","arguments":payload(mode, &arguments("continued-arguments"))}]}});
    let path = format!("/api/worker/activity-tasks/{}/continuation/complete", activity["task_id"].as_str().unwrap());
    let (status, done) = post(app, &path, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["continuation"]["outcome"], "accepted", "{done}");
    // The receipt's digest is taken after conversion: an exact resend in
    // the same encoding, and one carrying the same bytes in the
    // other encoding, both return the committed decision.
    let (status, retry) = post(app, &path, body.clone()).await;
    assert_eq!((status, &retry["recorded"], &retry["continuation"]), (StatusCode::OK, &json!(false), &done["continuation"]), "{retry}");
    let other = if mode == Mode::Json { Mode::Binary } else { Mode::Json };
    let mut switched = body.clone();
    switched["result"] = payload(other, &value("activity-result"));
    switched["continuation"]["commands"][0]["arguments"] = payload(other, &arguments("continued-arguments"));
    let (status, retry) = post(app, &path, switched).await;
    assert_eq!((status, &retry["continuation"]), (StatusCode::OK, &done["continuation"]), "{retry}");
    let mut changed = body.clone();
    changed["result"] = payload(mode, &value("another-result"));
    let (status, refused) = post(app, &path, changed).await;
    assert_eq!(status, StatusCode::CONFLICT, "a changed value is another request: {refused}");

    // The continued activity completes as a binary activity worker would.
    let second = claim(app, &worker, "activity").await;
    assert!(second.is_object(), "the continued activity is leased");
    let (status, body) = post(app, &format!("/api/worker/activity-tasks/{}/complete", second["task_id"].as_str().unwrap()),
        json!({"lease_owner":worker,"activity_attempt_id":second["activity_attempt_id"],"result":envelope(Payload::Long(2))})).await;
    assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{body}");
    let task = claim_workflow(app, &worker, &main).await;
    complete(app, &task, idle()).await;

    // An update: its result.
    let (status, update) = request(app, "POST", &format!("/api/workflows/{main}/update/set"),
        json!({"input":envelope(Payload::Array(vec![Payload::Array(vec![Payload::Long(3)])])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    let task = claim_workflow(app, &worker, &main).await;
    assert_eq!(applied_update(&task), update["update_id"], "{task}");
    complete(app, &task, json!([{"type":"complete_update","update_id":update["update_id"],
        "result":payload(mode, &value("update-result"))}])).await;

    // A query: its result envelope reaches the caller as binary, in the
    // writer's map order.
    let query_path = format!("/api/workflows/{main}/runs/{}/query/state", main_run["run_id"].as_str().unwrap());
    let waiting = {
        let app = app.clone();
        tokio::spawn(async move { request(&app, "POST", &query_path, json!({"input":envelope(Payload::Array(vec![]))})).await })
    };
    let query = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let task = claim(app, &worker, "query").await;
            if !task.is_null() {
                break task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("the query is offered");
    let (status, body) = post(app, &format!("/api/worker/query-tasks/{}/complete", query["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":worker,"query_task_attempt":query["query_task_attempt"],
            "result_envelope":payload(mode, &value("query-result"))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, answer) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["result_envelope"], json!({"codec":"avro","blob":stored(&value("query-result"))}), "{answer}");

    // A second update, then continue-as-new.
    let (status, update) = request(app, "POST", &format!("/api/workflows/{main}/update/set"),
        json!({"input":envelope(Payload::Array(vec![Payload::Array(vec![Payload::Long(4)])])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    let task = claim_workflow(app, &worker, &main).await;
    complete(app, &task, json!([
        {"type":"complete_update","update_id":update["update_id"],"result":payload(mode, &value("second-update-result"))},
        {"type":"continue_as_new","arguments":payload(mode, &arguments("continue-as-new"))},
    ])).await;
    let task = claim_workflow(app, &worker, &main).await;
    let next_run = task["run_id"].clone();
    assert_ne!(next_run, main_run["run_id"]);
    complete(app, &task, json!([{"type":"complete_workflow","result":payload(mode, &value("final-result"))}])).await;

    let mut runs = Vec::new();
    for (workflow, run) in [(&main, &main_run["run_id"]), (&main, &next_run), (&child, &child_run), (&target, &target_run["run_id"])] {
        runs.push(Stored { blobs: stored_blobs(app, workflow, run).await });
    }
    (runs, answer)
}

/// The continuation v2 request, from a sticky worker's cache.
async fn continuation_v2(app: &Router, mode: Mode) -> Vec<String> {
    let worker = format!("w1-v2-{}", mode.name());
    let entry = json!({"supported":true,"minimum_protocol_version":"1.18"});
    let (status, body) = post(app, "/api/worker/register", json!({"worker_id":worker,"task_queue":worker,"runtime":"php",
        "build_id":"build-1","supported_workflow_types":["echo"],"supported_activity_types":["act"],
        "capabilities":["sticky_execution","sticky_history_suffix"],
        "capability_manifest":{"local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},"sticky_execution":entry,
            "sticky_history_suffix":{"supported":true,"minimum_protocol_version":"1.18","version":1}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let workflow = format!("{worker}-run");
    start_on(app, &workflow, "echo", &worker).await;
    let task = claim_workflow(app, &worker, &workflow).await;
    let sticky = |task: &Value, through: &Value| json!({"worker_id":task["lease_owner"],"workflow_id":task["workflow_id"],
        "run_id":task["run_id"],"build_id":"build-1","ttl_seconds":300,"history_last_sequence":through});
    let poll = |id: &str| json!({"worker_id":worker,"task_queue":worker,"poll_request_id":id,"timeout_seconds":0});
    let mut body = completion(&task, json!([{"type":"schedule_activity","activity_type":"act",
        "arguments":payload(mode, &arguments("v2-arguments"))}]));
    body["sticky_cache"] = sticky(&task, &task["history_last_sequence"]);
    body["activity_poll"] = poll(&format!("{worker}-seed"));
    body["continuation_tail"] = json!({"version":2});
    let (status, seeded) = post(app, &task_path(&task, "complete"), body).await;
    assert_eq!(status, StatusCode::OK, "{seeded}");
    let activity = seeded["activity_poll"]["answer"]["task"].clone();
    let tail = &seeded["continuation_tail"];
    let through = &tail["last_sequence"];
    let last = tail["history_events"].as_array().unwrap().last().unwrap()["id"].clone();
    let body = json!({"lease_owner":activity["lease_owner"],"activity_attempt_id":activity["activity_attempt_id"],
        "result":payload(mode, &value("v2-activity-result")),
        "workflow_poll":poll(&format!("{worker}-workflow")),"activity_poll":poll(&format!("{worker}-activity")),
        "continuation":{"version":2,"history_through_sequence":through,"history_last_event_id":last,
            "sticky_cache":sticky(&activity, through),
            "commands":[{"type":"complete_workflow","result":payload(mode, &value("v2-workflow-result"))}]}});
    let (status, done) = post(app, &format!("/api/worker/activity-tasks/{}/continuation/complete",
        activity["task_id"].as_str().unwrap()), body).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["continuation"]["outcome"], "accepted", "{done}");
    stored_blobs(app, &workflow, &activity["run_id"]).await
}

async fn discovery(app: &Router) -> Value {
    let (status, body) = request(app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut without = body.clone();
    without["capabilities"].as_object_mut().unwrap().remove(CAPABILITY);
    assert!(!without.to_string().contains("workflow_worker_input"), "{without}");
    json!({"capabilities": body["capabilities"], "worker_protocol": body["worker_protocol"]})
}

/// One leased workflow task, query task and activity to aim the default-off
/// and refusal checks at. Nothing here is completed.
struct Targets {
    workflow: Value,
    activity: Value,
    query: Value,
    worker: String,
}

async fn targets(app: &Router, name: &str) -> Targets {
    let worker = format!("w1-{name}");
    register_worker(app, &worker).await;
    let workflow = format!("{worker}-run");
    let started = start_on(app, &workflow, "echo", &worker).await;
    let task = claim_workflow(app, &worker, &workflow).await;
    complete(app, &task, json!([{"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))}])).await;
    let activity = claim(app, &worker, "activity").await;
    // A pending query, its task leased.
    let query_path = format!("/api/workflows/{workflow}/runs/{}/query/state", started["run_id"].as_str().unwrap());
    {
        let app = app.clone();
        tokio::spawn(async move { request(&app, "POST", &query_path, json!({"input":envelope(Payload::Array(vec![]))})).await });
    }
    let query = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let task = claim(app, &worker, "query").await;
            if !task.is_null() {
                break task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("the query is offered");
    // The workflow task the activity's completion would resume is not yet
    // ready; lease a fresh one through a signal-free update.
    let (status, update) = request(app, "POST", &format!("/api/workflows/{workflow}/update/set"),
        json!({"input":envelope(Payload::Array(vec![Payload::Array(vec![])])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    let workflow_task = claim_workflow(app, &worker, &workflow).await;
    Targets { workflow: workflow_task, activity, query, worker }
}

impl Targets {
    /// Each route's body with `envelope` in one admitted member.
    fn bodies(&self, envelope: &str) -> Vec<(String, String, &'static str)> {
        let task = &self.workflow;
        let who = format!(r#""lease_owner":{},"workflow_task_attempt":{}"#, task["lease_owner"], task["workflow_task_attempt"]);
        let activity = format!(r#""lease_owner":{},"activity_attempt_id":{}"#, json!(self.worker), self.activity["activity_attempt_id"]);
        let poll = format!(r#""workflow_poll":{{"worker_id":{},"task_queue":{},"poll_request_id":"refused","timeout_seconds":0}}"#,
            json!(self.worker), json!(self.worker));
        let continuation = |result: &str, command: &str| format!(
            r#"{{{activity},"result":{result},{poll},"continuation":{{"version":1,"history_through_sequence":1,"history_last_event_id":"x","commands":[{command}]}}}}"#);
        let binary = json!({"codec":"avro","blob":stored(&Payload::Long(1))}).to_string();
        vec![
            (task_path(task, "complete"), format!(r#"{{{who},"commands":[{{"type":"complete_workflow","result":{envelope}}}]}}"#), "commands.0.result"),
            (task_path(task, "complete"), format!(r#"{{{who},"commands":[{{"type":"record_side_effect","result":{envelope}}}]}}"#), "commands.0.result"),
            (task_path(task, "cancellation-scopes/checkpoint"),
                format!(r#"{{{who},"checkpoint_id":"c","start_sequence":1,"commands":[{{"type":"record_side_effect","result":{envelope}}}]}}"#),
                "commands.0.result"),
            (format!("/api/worker/activity-tasks/{}/continuation/complete", self.activity["task_id"].as_str().unwrap()),
                continuation(envelope, &format!(r#"{{"type":"complete_workflow","result":{binary}}}"#)), "result"),
            (format!("/api/worker/activity-tasks/{}/continuation/complete", self.activity["task_id"].as_str().unwrap()),
                continuation(&binary, &format!(r#"{{"type":"complete_workflow","result":{envelope}}}"#)), "continuation.commands.0.result"),
            (format!("/api/worker/query-tasks/{}/complete", self.query["query_task_id"].as_str().unwrap()),
                format!(r#"{{"lease_owner":{},"query_task_attempt":{},"result_envelope":{envelope}}}"#,
                    json!(self.worker), self.query["query_task_attempt"]), "result_envelope"),
        ]
    }
}

fn avro_json(datum: &str) -> String {
    format!(r#"{{"codec":"avro-json","value":{datum}}}"#)
}

/// With the switch off, each member refuses `avro-json` with 422 and the
/// rows stay as they were.
async fn assert_refused_when_off(app: &Router, database: &TestDatabase, targets: &Targets, message: &str) {
    let rows = table_counts(database).await;
    for (path, body, field) in targets.bodies(&avro_json(r#"{"value":null}"#)) {
        let (status, refused) = post_raw(app, &path, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{message} {path} {field}: {refused}");
        assert!(refused.to_string().contains("unsupported_payload_codec"), "{message} {path} {field}: {refused}");
        assert!(refused.to_string().contains("DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED"), "{message} {path} {field}: {refused}");
        assert_eq!(table_counts(database).await, rows, "{message} {path} {field}");
    }
}

#[tokio::test]
async fn avro_json_workflow_worker_input_stores_what_a_binary_worker_stores_and_rolls_back() {
    let database = TestDatabase::new().await;

    // Unset: no member, and every route refuses the envelope with no write.
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let off = discovery(&app).await;
    assert!(off["capabilities"].get(CAPABILITY).is_none(), "{off}");
    let refused = targets(&app, "refused").await;
    assert_refused_when_off(&app, &database, &refused, "switch unset").await;
    // The other Avro JSON switches do not reach these routes.
    let others = router(runtime.clone().with_avro_json_signal_input(true)
        .with_avro_json_selected_run_signal_input(true).with_avro_json_signal_with_start_input(true)
        .with_avro_json_activity_poll(true).with_avro_json_activity_worker_input(true));
    assert_refused_when_off(&others, &database, &refused, "other switches on").await;
    drop((app, others));
    runtime.close().await;

    let runtime = database.open().await.unwrap().with_avro_json_workflow_worker_input(true);
    let app = router(runtime.clone());
    let mut on = off.clone();
    on["capabilities"][CAPABILITY] = json!({"supported": true, "version": 1});
    assert_eq!(discovery(&app).await, on);

    // The none driver gets no member and is refused before any conversion.
    let anonymous = router(runtime.clone().with_auth_options(true, false));
    assert_eq!(discovery(&anonymous).await, off);
    let rows = table_counts(&database).await;
    for (path, body, field) in refused.bodies(&avro_json(r#"{"value":null}"#)) {
        let (status, answer) = post_raw(&anonymous, &path, body).await;
        assert_eq!((status, answer["reason"].as_str()), (StatusCode::FORBIDDEN, Some("avro_json_requires_identity")), "{field}: {answer}");
    }
    assert_eq!(table_counts(&database).await, rows);
    drop(anonymous);

    // Malformed, oversized and repeated-member input: refused, no write, and
    // the leases stay usable.
    let too_deep = format!("{}{{\"value\":null}}{}",
        r#"{"value":{"durable_workflow.protocol.ArrayValue":{"items":["#.repeat(66), "]}}}".repeat(66));
    let too_many = format!(r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{}]}}}}}}"#,
        vec![r#"{"value":null}"#; 16_384].join(","));
    let expanded = format!(r#"{{"value":{{"durable_workflow.protocol.StringValue":{{"string":"{}"}}}}}}"#,
        "x".repeat(2 * 1024 * 1024 / 4 * 3 + 64));
    for (envelope, status) in [
        (avro_json(r#"{"value":null,"value":null}"#), StatusCode::UNPROCESSABLE_ENTITY),
        (avro_json(r#"{"value":{"durable_workflow.protocol.LongValue":{"long":1e0}}}"#), StatusCode::UNPROCESSABLE_ENTITY),
        (avro_json(r#"{"value":{"durable_workflow.protocol.Unknown":{}}}"#), StatusCode::UNPROCESSABLE_ENTITY),
        (avro_json(&too_deep), StatusCode::UNPROCESSABLE_ENTITY),
        (avro_json(&too_many), StatusCode::UNPROCESSABLE_ENTITY),
        (avro_json(&expanded), StatusCode::PAYLOAD_TOO_LARGE),
        (r#"{"codec":"avro-json","value":{"value":null},"extra":1}"#.to_owned(), StatusCode::UNPROCESSABLE_ENTITY),
        (r#"{"codec":"avro-json","codec":"avro-json","value":{"value":null}}"#.to_owned(), StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        for (path, body, field) in refused.bodies(&envelope) {
            let (answer_status, answer) = post_raw(&app, &path, body).await;
            assert_eq!(answer_status, status, "{field} {path}: {answer}");
            assert_eq!(table_counts(&database).await, rows, "{field} {status}");
        }
    }
    let null = avro_json(r#"{"value":null}"#);
    let task = &refused.workflow;
    let who = format!(r#""lease_owner":{},"workflow_task_attempt":{}"#, task["lease_owner"], task["workflow_task_attempt"]);
    for body in [
        format!(r#"{{{who},"commands":[{{"type":"complete_workflow","result":{null},"result":{null}}}]}}"#),
        format!(r#"{{{who},"commands":[{{"type":"complete_workflow","type":"complete_workflow","result":{null}}}]}}"#),
        format!(r#"{{{who},"commands":[{{"type":"complete_workflow","result":{null}}}],"commands":[]}}"#),
    ] {
        let (status, answer) = post_raw(&app, &task_path(task, "complete"), body).await;
        assert_eq!((status, answer["reason"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_avro_json_request")), "{answer}");
        assert_eq!(table_counts(&database).await, rows);
    }

    // Every member, once in Avro JSON and once in binary: the same stored
    // bytes, run by run, and the same query answer.
    let (json_runs, json_answer) = scenario(&app, Mode::Json).await;
    let (binary_runs, binary_answer) = scenario(&app, Mode::Binary).await;
    assert_eq!(json_answer["result_envelope"], binary_answer["result_envelope"]);
    assert_eq!(json_answer["result"], binary_answer["result"]);
    let members = ["side-effect", "memo-b", "local-arguments", "local-result", "signal", "child-arguments",
        "activity-arguments", "target-result", "child-result", "activity-result", "continued-arguments", "update-result",
        "checkpoint-side-effect", "second-update-result", "continue-as-new", "final-result"];
    let all: Vec<String> = json_runs.iter().flat_map(|run| run.blobs.clone()).collect();
    let codec = ValueCodec::new().unwrap();
    for member in members {
        let written = all.iter().any(|blob| format!("{:?}", codec.decode(blob).unwrap()).contains(&format!("\"{member}\"")));
        assert!(written, "{member} is stored");
    }
    for (index, (json_run, binary_run)) in json_runs.iter().zip(&binary_runs).enumerate() {
        let differing: Vec<(usize, String, String)> = json_run.blobs.iter().zip(&binary_run.blobs).enumerate()
            .filter(|(_, (left, right))| left != right)
            .map(|(at, (left, right))| (at, format!("{:?}", codec.decode(left)), format!("{:?}", codec.decode(right))))
            .collect();
        assert!(differing.is_empty(), "run {index}: {differing:#?}");
        assert_eq!(json_run.blobs, binary_run.blobs, "run {index}: the same stored payload bytes");
    }
    assert_eq!(continuation_v2(&app, Mode::Json).await, continuation_v2(&app, Mode::Binary).await, "continuation v2");

    // A refused command still refuses after conversion, as binary does: a
    // command may not name its caller's authority (Server #1746).
    let task = &refused.workflow;
    let service = |mode| completion(task, json!([{"type":"start_service_operation","endpoint_name":"billing",
        "service_name":"approvals","operation_name":"approve","request_payload":payload(mode, &value("service")),
        "principal_subject":"admin"}]));
    let rows = table_counts(&database).await;
    let (json_status, json_refusal) = post(&app, &task_path(task, "complete"), service(Mode::Json)).await;
    let (binary_status, binary_refusal) = post(&app, &task_path(task, "complete"), service(Mode::Binary)).await;
    assert_eq!((json_status, &json_refusal["reason"]), (binary_status, &binary_refusal["reason"]), "{json_refusal}");
    assert_eq!(table_counts(&database).await, rows);
    let admitted = table_counts(&database).await;
    drop(app);
    runtime.close().await;

    // Rollback: restart with the switch off on the same rows. Avro JSON is
    // refused again with no write and binary work continues.
    let runtime = database.open().await.unwrap().with_avro_json_workflow_worker_input(false);
    let app = router(runtime.clone());
    assert_eq!(discovery(&app).await, off);
    assert_eq!(table_counts(&database).await, admitted);
    // Fresh targets: the first query's deadline may have passed by now.
    let rolled = targets(&app, "rollback").await;
    assert_refused_when_off(&app, &database, &rolled, "after rollback").await;
    let (status, body) = post(&app, &task_path(&refused.workflow, "complete"), completion(&refused.workflow,
        answering(&refused.workflow, json!([{"type":"complete_workflow","result":envelope(Payload::Long(5))}])))).await;
    assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "binary completion after rollback: {body}");
    drop(app);
    runtime.close().await;
    database.remove().await;
}
