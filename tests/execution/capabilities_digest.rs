//! Server #1877: the opt-in capabilities digest on every worker answer of a
//! whole workflow, carried polls included. Contract:
//! docs/contracts/server-capabilities-digest.md.
use super::*;

const HEADER: &str = "x-durable-workflow-server-capabilities-digest";
/// A member only the full capabilities object carries.
const BLOCK: &str = "supported_workflow_task_commands";

struct Answer {
    route: String,
    status: StatusCode,
    digest: Option<String>,
    bytes: Vec<u8>,
    json: Value,
}

async fn call(app: &Router, method: &str, path: &str, body: Value, held: Option<&str>) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-namespace", "default");
    request = if path.starts_with("/api/worker/") {
        request.header("x-durable-workflow-protocol-version", "1.20")
    } else {
        request.header("x-durable-workflow-control-plane-version", "2")
    };
    if let Some(held) = held {
        request = request.header(HEADER, held);
    }
    let body = if body.is_null() { Body::empty() } else { Body::from(body.to_string()) };
    let response = app.clone().oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let digest = response.headers().get(HEADER).map(|value| value.to_str().unwrap().to_owned());
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await.unwrap().to_vec();
    let json = serde_json::from_slice(&bytes).unwrap();
    Answer { route: format!("{method} {path}"), status, digest, bytes, json }
}

/// The worker capabilities `GET /api/cluster/info` advertises to this router.
async fn advertised(app: &Router) -> Value {
    let info = call(app, "GET", "/api/cluster/info", Value::Null, None).await;
    assert_eq!(info.status, StatusCode::OK);
    info.json["worker_protocol"]["server_capabilities"].clone()
}

pub(crate) fn digest_of(capabilities: &Value) -> String {
    use sha2::Digest;
    let hash = sha2::Sha256::digest(capabilities.to_string().as_bytes());
    format!("sha256:{}", hash.iter().map(|byte| format!("{byte:02x}")).collect::<String>())
}

/// One workflow with one activity, answered to a worker that holds `held`:
/// both polls, a workflow completion carrying an activity poll, an activity
/// completion carrying a workflow poll, and the final completion. Returns
/// every worker answer, and each carried answer as its own entry.
async fn one_workflow(app: &Router, queue: &str, held: Option<&str>) -> Vec<Answer> {
    let worker = format!("{queue}-worker");
    let mut answers = Vec::new();
    let registered = call(app, "POST", "/api/worker/register", json!({"worker_id":worker,"task_queue":queue,
        "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":["echo-activity"]}), held).await;
    assert_eq!(registered.status, StatusCode::CREATED, "{}", registered.json);
    let empty = call(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":0}), held).await;
    assert!(empty.json["task"].is_null(), "{}", empty.json);
    answers.push(empty);
    let started = call(app, "POST", "/api/workflows", json!({"workflow_id":queue,"workflow_type":"echo",
        "task_queue":queue,"input":envelope(Payload::Array(vec![]))}), None).await;
    assert_eq!(started.status, StatusCode::CREATED, "{}", started.json);

    let leased = call(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":0,"poll_request_id":format!("{queue}-1")}), held).await;
    let task = leased.json["task"].clone();
    assert_eq!(task["workflow_id"], json!(queue), "{}", leased.json);
    answers.push(leased);
    let mut body = completion(&task, json!([{"type":"schedule_activity","activity_type":"echo-activity",
        "arguments":envelope(Payload::Array(vec![]))}]));
    body["activity_poll"] = json!({"worker_id":worker,"task_queue":queue,"poll_request_id":format!("{queue}-2"),"timeout_seconds":0});
    let completed = call(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()), body, held).await;
    assert_eq!(completed.status, StatusCode::OK, "{}", completed.json);
    let activity = completed.json["activity_poll"]["answer"]["task"].clone();
    assert_eq!(activity["activity_type"], "echo-activity", "{}", completed.json);
    answers.push(completed);

    let body = json!({"lease_owner":worker,"activity_attempt_id":activity["activity_attempt_id"],
        "result":envelope(Payload::Long(7)),
        "workflow_poll":{"worker_id":worker,"task_queue":queue,"poll_request_id":format!("{queue}-3"),"timeout_seconds":0}});
    let recorded = call(app, "POST", &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()), body, held).await;
    assert_eq!(recorded.json["recorded"], true, "{}", recorded.json);
    let resumed = recorded.json["workflow_poll"]["answer"]["task"].clone();
    assert_eq!(resumed["workflow_id"], json!(queue), "{}", recorded.json);
    answers.push(recorded);

    let body = completion(&resumed, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]));
    let finished = call(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", resumed["task_id"].as_str().unwrap()), body, held).await;
    assert_eq!(finished.status, StatusCode::OK, "{}", finished.json);
    answers.push(finished);
    let heartbeat = call(app, "POST", "/api/worker/heartbeat", json!({"worker_id":worker}), held).await;
    assert_eq!(heartbeat.status, StatusCode::OK, "{}", heartbeat.json);
    answers.push(heartbeat);
    answers
}

/// Every `server_capabilities` member of an answer: the envelope's, and the
/// one in each carried poll's `answer`.
fn copies(answer: &Value) -> Vec<(&'static str, &Value)> {
    let mut copies = vec![("envelope", &answer["server_capabilities"])];
    for carried in ["activity_poll", "workflow_poll"] {
        if let Some(copy) = answer.get(carried).and_then(|poll| poll["answer"].get("server_capabilities")) {
            copies.push((carried, copy));
        }
    }
    copies
}

/// Server #2017: every worker answer but a registration's carries one
/// capabilities object, the same for every worker whatever it negotiated.
/// `GET /api/cluster/info` publishes it and its digest as
/// `worker_protocol.answer_capabilities` and `answer_capabilities_digest`,
/// beside `server_capabilities`, the full set a worker can negotiate. A
/// worker that cannot resolve a digest string reads the object there.
#[tokio::test]
async fn cluster_info_publishes_the_object_worker_answers_carry_and_its_digest() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    let info = call(&app, "GET", "/api/cluster/info", Value::Null, None).await;
    assert_eq!(info.status, StatusCode::OK, "{}", info.json);
    let protocol = &info.json["worker_protocol"];
    let answer = protocol["answer_capabilities"].clone();
    let digest = protocol["answer_capabilities_digest"].as_str().unwrap().to_owned();
    assert_eq!(digest_of(&answer), digest);
    assert!(answer.get(BLOCK).is_some(), "{answer}");
    // The full set is a superset: it adds what a registration negotiates,
    // such as workflow task turns at protocol 1.24.
    let full = protocol["server_capabilities"].as_object().unwrap();
    for (key, value) in answer.as_object().unwrap() {
        assert_eq!(full.get(key), Some(value), "{key}");
    }
    assert!(full.contains_key("workflow_task_turns") && answer.get("workflow_task_turns").is_none(), "{answer}");

    // A worker at 1.20 and one that negotiates turns get different
    // registration answers...
    let register = |worker: &str, turns: bool| {
        let mut manifest = json!({
            "local_activities": {"supported": false, "minimum_protocol_version": "1.18"},
            "worker_sessions": {"supported": false, "minimum_protocol_version": "1.18"},
            "sticky_execution": {"supported": false, "minimum_protocol_version": "1.18"},
        });
        if turns {
            manifest["workflow_task_turns"] = json!({"supported": true, "minimum_protocol_version": "1.24"});
        }
        json!({"worker_id":worker,"task_queue":"digest-negotiated","runtime":"python",
            "supported_workflow_types":["echo"],"supported_activity_types":[],"capability_manifest":manifest})
    };
    let plain = call(&app, "POST", "/api/worker/register", register("plain", false), Some("none")).await;
    assert_eq!(plain.status, StatusCode::CREATED, "{}", plain.json);
    assert!(plain.json["server_capabilities"].get("workflow_task_turns").is_none(), "{}", plain.json);
    let turns = call(&app, "POST", "/api/worker/register", register("turns", true), Some("none")).await;
    assert_eq!(turns.status, StatusCode::CREATED, "{}", turns.json);
    assert_eq!(turns.json["protocol_version"], "1.24", "{}", turns.json);
    assert!(turns.json["server_capabilities"]["workflow_task_turns"].is_object(), "{}", turns.json);

    // ...but every other answer to either carries the published object: in
    // full without the header, tagged with its digest for `none`, and as the
    // digest string once the worker holds it.
    for worker in ["plain", "turns"] {
        let poll = json!({"worker_id":worker,"task_queue":"digest-negotiated","timeout_seconds":0});
        let full = call(&app, "POST", "/api/worker/workflow-tasks/poll", poll.clone(), None).await;
        assert_eq!(full.json["server_capabilities"], answer, "{worker}");
        let tagged = call(&app, "POST", "/api/worker/workflow-tasks/poll", poll.clone(), Some("none")).await;
        assert_eq!(tagged.digest.as_deref(), Some(digest.as_str()), "{worker}");
        let mut copy = tagged.json["server_capabilities"].clone();
        assert_eq!(copy.as_object_mut().unwrap().remove("digest"), Some(json!(digest)), "{worker}");
        assert_eq!(copy, answer, "{worker}");
        let held = call(&app, "POST", "/api/worker/workflow-tasks/poll", poll.clone(), Some(&digest)).await;
        assert_eq!(held.json["server_capabilities"], json!(digest), "{worker}");
        let heartbeat = call(&app, "POST", "/api/worker/heartbeat", json!({"worker_id":worker}), Some(&digest)).await;
        assert_eq!(heartbeat.json["server_capabilities"], json!(digest), "{worker}: {}", heartbeat.json);
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_opted_in_worker_gets_the_digest_and_not_the_block_on_every_answer() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let capabilities = advertised(&app).await;
    let current = digest_of(&capabilities);
    let block = capabilities.to_string().len();

    // A worker without a digest learns it from one tagged copy.
    register(&app, "worker", json!(["echo"]), json!(["echo"])).await;
    let first = call(&app, "POST", "/api/worker/heartbeat", json!({"worker_id":"worker"}), Some("none")).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.json);
    assert_eq!(first.digest.as_deref(), Some(current.as_str()));
    let mut tagged = capabilities.clone();
    tagged["digest"] = json!(current);
    assert_eq!(first.json["server_capabilities"], tagged);

    let answers = one_workflow(&app, "digest-opted-in", Some(&current)).await;
    assert_eq!(answers.iter().map(|answer| copies(&answer.json).len()).sum::<usize>(), answers.len() + 2,
        "both carried polls were answered");
    for answer in &answers {
        assert_eq!(answer.digest.as_deref(), Some(current.as_str()), "{}", answer.route);
        for (slot, copy) in copies(&answer.json) {
            assert_eq!(*copy, json!(current), "{} {slot}: {}", answer.route, answer.json);
        }
        assert!(!String::from_utf8_lossy(&answer.bytes).contains(BLOCK), "{}: {}", answer.route, answer.json);
    }
    // The leased workflow poll is smaller than the block it no longer carries.
    let leased = &answers[1];
    assert!(leased.json["task"].is_object());
    assert!(leased.bytes.len() < block, "{} bytes, block {block}", leased.bytes.len());
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_worker_that_does_not_opt_in_gets_the_unchanged_envelope() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let capabilities = advertised(&app).await;

    let answers = one_workflow(&app, "digest-not-opted-in", None).await;
    for answer in &answers {
        assert_eq!(answer.digest, None, "{}: no digest header", answer.route);
        assert_eq!(answer.json["protocol_version"], "1.20", "{}", answer.route);
        for (slot, copy) in copies(&answer.json) {
            // The whole object, exactly as discovery advertises it, and no `digest` member.
            assert_eq!(*copy, capabilities, "{} {slot}", answer.route);
        }
        let text = String::from_utf8_lossy(&answer.bytes);
        assert_eq!(text.matches(BLOCK).count(), copies(&answer.json).len(), "{}", answer.route);
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn the_digest_changes_exactly_when_the_capabilities_change() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let plain = router(runtime.clone());
    // The same database behind an instance that advertises one more
    // response projection: its worker capabilities differ.
    let projecting = router(runtime.clone().with_avro_json_activity_poll(true));
    let plain_capabilities = advertised(&plain).await;
    let projecting_capabilities = advertised(&projecting).await;
    assert_ne!(plain_capabilities, projecting_capabilities);
    let plain_digest = digest_of(&plain_capabilities);
    let projecting_digest = digest_of(&projecting_capabilities);
    assert_ne!(plain_digest, projecting_digest);

    register(&plain, "worker", json!(["echo"]), json!(["echo"])).await;
    // A successful answer: it carries the capabilities of the instance that answered.
    let heartbeat = |app: &Router, held: String| {
        let app = app.clone();
        async move {
            let answer = call(&app, "POST", "/api/worker/heartbeat", json!({"worker_id":"worker"}), Some(&held)).await;
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.json);
            answer
        }
    };
    // Unchanged capabilities: the same digest on every answer, every time.
    for _ in 0..3 {
        let answer = heartbeat(&plain, plain_digest.clone()).await;
        assert_eq!(answer.digest.as_deref(), Some(plain_digest.as_str()));
        assert_eq!(answer.json["server_capabilities"], json!(plain_digest));
    }
    // Changed capabilities: a worker holding the old digest gets the new
    // object in full, tagged with its new digest, and then the digest alone.
    let moved = heartbeat(&projecting, plain_digest.clone()).await;
    assert_eq!(moved.digest.as_deref(), Some(projecting_digest.as_str()));
    let mut tagged = projecting_capabilities.clone();
    tagged["digest"] = json!(projecting_digest);
    assert_eq!(moved.json["server_capabilities"], tagged);
    let settled = heartbeat(&projecting, projecting_digest.clone()).await;
    assert_eq!(settled.json["server_capabilities"], json!(projecting_digest));
    // And back: the digest is a function of the capabilities alone.
    let back = heartbeat(&plain, projecting_digest.clone()).await;
    assert_eq!(back.digest.as_deref(), Some(plain_digest.as_str()));
    let mut tagged = plain_capabilities.clone();
    tagged["digest"] = json!(plain_digest);
    assert_eq!(back.json["server_capabilities"], tagged);
    runtime.close().await;
    database.remove().await;
}

/// Server #1877: the bytes of each worker answer of one workflow, without the
/// header and with the held digest, and the published stream envelope admits
/// every opted-in copy. `cargo test --test execution bytes_per_poll -- --nocapture`
/// prints the table.
#[tokio::test]
async fn bytes_per_poll_with_and_without_the_digest() {
    use published_schemas::Specs;
    const STREAM: &str = "worker-protocol-stream.asyncapi.yaml";
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let capabilities = advertised(&app).await;
    let current = digest_of(&capabilities);
    let full = one_workflow(&app, "bytes-a", None).await;
    let compact = one_workflow(&app, "bytes-b", Some(&current)).await;
    assert_eq!(full.len(), compact.len());

    let envelope = &Specs::get().document(STREAM)["components"]["schemas"]["ProtocolEnvelope"];
    let names = ["empty workflow poll", "leased workflow poll", "workflow completion + activity poll",
        "activity completion + workflow poll", "final workflow completion", "heartbeat"];
    let (mut full_total, mut compact_total) = (0, 0);
    eprintln!("{:<40} {:>10} {:>10}", "worker answer", "full B", "digest B");
    for ((name, full), compact) in names.iter().zip(&full).zip(&compact) {
        eprintln!("{name:<40} {:>10} {:>10}", full.bytes.len(), compact.bytes.len());
        full_total += full.bytes.len();
        compact_total += compact.bytes.len();
        // Each answer, and each carried poll's answer, is a stream envelope.
        let mut envelopes = vec![&compact.json];
        envelopes.extend(["activity_poll", "workflow_poll"].iter().filter_map(|carried| compact.json[carried].get("answer")));
        for answer in envelopes.into_iter().chain(std::iter::once(&full.json)) {
            let errors = Specs::get().errors(STREAM, envelope, answer);
            assert!(errors.is_empty(), "{name}: {errors:?}");
        }
        // What the digest saves is the block's copies, and nothing else.
        let saved = full.bytes.len() - compact.bytes.len();
        let copies = copies(&full.json).len();
        assert!(saved >= copies * (capabilities.to_string().len() - 100), "{name}: saved {saved}");
    }
    eprintln!("{:<40} {full_total:>10} {compact_total:>10}", "one workflow, one activity");
    // A poll that finds no task is a few hundred bytes, not the block.
    assert!(compact[0].bytes.len() < 512, "{} bytes", compact[0].bytes.len());
    assert!(full[0].bytes.len() > capabilities.to_string().len());
    // A digest string that is not one is refused by the envelope.
    let mut forged = compact[0].json.clone();
    forged["server_capabilities"] = json!("sha256:not-a-digest");
    assert!(!Specs::get().errors(STREAM, envelope, &forged).is_empty());
    runtime.close().await;
    database.remove().await;
}

/// Server #1916: every worker answer of one workflow (registration, both
/// polls, both carried-poll completions, the final completion and a
/// heartbeat), for each way a worker can hold the digest, from a plain
/// instance and from one that advertises a response projection.
async fn wire_answers() -> Vec<(String, Vec<u8>)> {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let mut captured = Vec::new();
    for (instance, app) in [("plain", router(runtime.clone())), ("projecting", router(runtime.clone().with_avro_json_activity_poll(true)))] {
        let current = digest_of(&advertised(&app).await);
        let stale = format!("sha256:{}", "0".repeat(64));
        for (mode, held) in [("none", None), ("unheld", Some("none")), ("stale", Some(stale.as_str())), ("current", Some(current.as_str()))] {
            let queue = format!("wire-{instance}-{mode}");
            let registered = call(&app, "POST", "/api/worker/register", json!({"worker_id":format!("{queue}-registration"),
                "task_queue":queue,"runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":["echo-activity"]}), held).await;
            captured.push((format!("{instance}-{mode}-0-register"), registered.bytes));
            for (index, answer) in one_workflow(&app, &queue, held).await.into_iter().enumerate() {
                let route: String = answer.route.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
                captured.push((format!("{instance}-{mode}-{}-{route}", index + 1), answer.bytes));
            }
        }
    }
    runtime.close().await;
    database.remove().await;
    captured
}

/// An answer's bytes with what differs between two runs of one workflow
/// masked: IDs, clock readings, the ready age, the registration token, a
/// heartbeat's retention pass (throttled by the process clock) and the
/// stored history's size. Each is
/// replaced where it stands; every other byte is kept.
fn masked(bytes: &[u8]) -> String {
    let mut text = std::str::from_utf8(bytes).unwrap().to_owned();
    for (pattern, mask) in [
        // First, because 26 digits in a row in a token look like an ID.
        (r#""registration_token":"[0-9a-f]{32}""#, r#""registration_token":"<token>""#),
        ("[0-9A-HJKMNP-TV-Z]{26}", "<id>"),
        (r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z", "<time>"),
        (r#""ready_age_ms":\d+"#, r#""ready_age_ms":<age>"#),
        (r#""retention":\{[^}]*\}"#, r#""retention":<retention>"#),
        // The stored history's size counts stored clock readings, which can
        // take more or fewer digits from run to run.
        (r#""history_size_bytes":\d+"#, r#""history_size_bytes":<size>"#),
    ] {
        text = regex_lite::Regex::new(pattern).unwrap().replace_all(&text, mask).into_owned();
    }
    text
}

/// Server #1916: handlers put a slot where `server_capabilities` goes, and
/// the digest layer writes it. Every worker answer of one workflow is the
/// same bytes as when the handlers built the object, with no header, an
/// unheld or stale digest, and the current digest, from a plain instance and
/// from a projecting one. Byte for byte, once the IDs and clock readings
/// that differ between any two runs are masked.
#[tokio::test]
async fn slotted_answers_are_the_bytes_the_built_answers_were() {
    durable_workflow_server::runtime::inline_server_capabilities(true);
    let built = wire_answers().await;
    durable_workflow_server::runtime::inline_server_capabilities(false);
    let slotted = wire_answers().await;
    assert_eq!(built.len(), slotted.len());
    assert_eq!(built.len(), 56);
    for ((name, built), (_, slotted)) in built.iter().zip(&slotted) {
        let (built, slotted) = (masked(built), masked(slotted));
        assert!(built == slotted, "{name}:\nbuilt   {built}\nslotted {slotted}");
        // No slot reaches a worker.
        assert!(!slotted.contains("\\u0000server_capabilities"), "{name}: {slotted}");
    }
    // Both kinds of carried poll, with each kind of copy.
    let carried = |mode: &str, member: &str| {
        let (_, bytes) = slotted.iter().find(|(name, bytes)| name.starts_with(mode)
            && serde_json::from_slice::<Value>(bytes).unwrap()[member]["answer"]["task"].is_object()).unwrap();
        serde_json::from_slice::<Value>(bytes).unwrap()[member]["answer"]["server_capabilities"].clone()
    };
    assert!(carried("plain-none-", "activity_poll")["supported_workflow_task_commands"].is_array());
    assert!(carried("plain-none-", "workflow_poll")["supported_workflow_task_commands"].is_array());
    assert!(carried("plain-stale-", "workflow_poll")["digest"].is_string());
    assert!(carried("projecting-current-", "activity_poll").as_str().is_some_and(|digest| digest.starts_with("sha256:")));
}

/// Every column of every base table whose text holds a capabilities slot,
/// as `table.column`, on any backend.
async fn stored_slots(database: &TestDatabase) -> Vec<String> {
    let columns = text_rows(database,
        "SELECT m.name, p.name FROM sqlite_master m JOIN pragma_table_info(m.name) p WHERE m.type='table' ORDER BY 1, 2",
        "SELECT c.table_name::text, c.column_name::text FROM information_schema.columns c JOIN information_schema.tables t ON t.table_schema=c.table_schema AND t.table_name=c.table_name WHERE c.table_schema='public' AND t.table_type='BASE TABLE' ORDER BY 1, 2",
        "SELECT CAST(c.table_name AS CHAR), CAST(c.column_name AS CHAR) FROM information_schema.columns c JOIN information_schema.tables t ON t.table_schema=c.table_schema AND t.table_name=c.table_name WHERE c.table_schema=DATABASE() AND t.table_type='BASE TABLE' ORDER BY 1, 2").await;
    assert!(columns.len() > 100, "{} columns", columns.len());
    // A slot's text, whatever escapes a backend stores it with.
    let mut counts = Vec::new();
    // SQLite allows 500 terms in one compound SELECT.
    for columns in columns.chunks(200) {
        let union = |found: &dyn Fn(&str) -> String| columns.iter()
            .map(|(table, column)| format!("SELECT '{table}.{column}', CAST(COUNT(*) AS {}) FROM {table} WHERE {}",
                if matches!(database, TestDatabase::MySql { .. }) { "CHAR" } else { "TEXT" }, found(column)))
            .collect::<Vec<_>>().join(" UNION ALL ");
        counts.extend(text_rows(database,
            &union(&|column| format!("instr(CAST(\"{column}\" AS TEXT), 'server_capabilities:') > 0")),
            &union(&|column| format!("position('server_capabilities:' in \"{column}\"::text) > 0")),
            &union(&|column| format!("LOCATE('server_capabilities:', CAST(`{column}` AS CHAR)) > 0"))).await);
    }
    assert_eq!(counts.len(), columns.len());
    counts.into_iter().filter(|(_, count)| count != "0").map(|(column, _)| column).collect()
}

/// Server #1916 review: nothing an answer is replayed from holds a slot, and
/// a replay after a restart (a new slot nonce) sends the current block or the
/// digest, never a slot: a duplicate leased poll, a workflow completion
/// carrying an activity poll and an activity completion carrying a workflow
/// poll, each replayed by the same request after the restart, with and
/// without the held digest. (A replayed completion is its stored receipt,
/// without the carried poll.)
#[tokio::test]
async fn replays_after_a_restart_send_the_current_capabilities() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let capabilities = advertised(&app).await;
    let current = digest_of(&capabilities);
    let (queue, worker) = ("restart-replay", "restart-replay-worker");
    let registered = call(&app, "POST", "/api/worker/register", json!({"worker_id":worker,"task_queue":queue,
        "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":["echo-activity"]}), None).await;
    assert_eq!(registered.status, StatusCode::CREATED, "{}", registered.json);
    let started = call(&app, "POST", "/api/workflows", json!({"workflow_id":queue,"workflow_type":"echo",
        "task_queue":queue,"input":envelope(Payload::Array(vec![]))}), None).await;
    assert_eq!(started.status, StatusCode::CREATED, "{}", started.json);

    // Each request is answered, the process "restarts", and the same request
    // is replayed from what the earlier process stored.
    let replayed = |path: String, body: Value| {
        let (app, capabilities, current) = (app.clone(), capabilities.clone(), current.clone());
        async move {
            let first = call(&app, "POST", &path, body.clone(), None).await;
            assert_eq!(first.status, StatusCode::OK, "{path}: {}", first.json);
            durable_workflow_server::runtime::restart_capabilities_nonce();
            for held in [None, Some(current.as_str())] {
                let replay = call(&app, "POST", &path, body.clone(), held).await;
                // A duplicate activity completion answers its stored receipt with 409.
                assert!(matches!(replay.status, StatusCode::OK | StatusCode::CONFLICT), "{path}: {}", replay.json);
                assert!(replay.json["task_id"].is_string() || replay.json["task"].is_object(), "{path}: {}", replay.json);
                assert!(!String::from_utf8_lossy(&replay.bytes).contains("server_capabilities:"), "{path}: {}", replay.json);
                // A replayed completion never revives its carried poll.
                assert!(replay.json.get("server_capabilities").is_some(), "{path}: {}", replay.json);
                for (slot, copy) in copies(&replay.json) {
                    let expected = if held.is_some() { json!(current) } else { capabilities.clone() };
                    assert_eq!(*copy, expected, "{path} {slot} {held:?}");
                }
            }
            first.json
        }
    };
    let poll = json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":0,"poll_request_id":"restart-1"});
    let leased = replayed("/api/worker/workflow-tasks/poll".into(), poll).await;
    let task = leased["task"].clone();
    assert_eq!(task["workflow_id"], json!(queue), "{leased}");

    let mut body = completion(&task, json!([{"type":"schedule_activity","activity_type":"echo-activity",
        "arguments":envelope(Payload::Array(vec![]))}]));
    body["activity_poll"] = json!({"worker_id":worker,"task_queue":queue,"poll_request_id":"restart-2","timeout_seconds":0});
    let completed = replayed(format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()), body).await;
    let activity = completed["activity_poll"]["answer"]["task"].clone();
    assert_eq!(activity["activity_type"], "echo-activity", "{completed}");

    let body = json!({"lease_owner":worker,"activity_attempt_id":activity["activity_attempt_id"],
        "result":envelope(Payload::Long(7)),
        "workflow_poll":{"worker_id":worker,"task_queue":queue,"poll_request_id":"restart-3","timeout_seconds":0}});
    let recorded = replayed(format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()), body).await;
    assert_eq!(recorded["workflow_poll"]["answer"]["task"]["workflow_id"], json!(queue), "{recorded}");

    // No table holds a slot: receipts, poll answers and task payloads are
    // stored before an answer gets its capabilities.
    assert_eq!(stored_slots(&database).await, Vec::<String>::new());
    runtime.close().await;
    database.remove().await;
}
