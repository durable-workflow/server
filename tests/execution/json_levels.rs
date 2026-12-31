//! JSON that is stored as JSON nests at most 24 levels in a request. Every
//! database takes that much, and gives it back.
use super::task_retry::unsafe_poll;
use super::*;

/// `body` with lists where it has the text "nested", so that it nests `levels` in all.
fn filled(body: &Value, levels: usize) -> Value {
    fn fill(value: &mut Value, left: usize) {
        match value {
            Value::String(text) if text == "nested" => *value = (0..left).fold(json!(1), |inner, _| json!([inner])),
            Value::Array(items) => items.iter_mut().for_each(|item| fill(item, left.saturating_sub(1))),
            Value::Object(members) => members.values_mut().for_each(|member| fill(member, left.saturating_sub(1))),
            _ => {}
        }
    }
    let mut body = body.clone();
    fill(&mut body, levels);
    body
}

/// Refuses 25 levels by the field's name, then takes 24.
async fn send(app: &Router, path: &str, field: &str, body: Value) -> Value {
    let (status, refused) = request(app, "POST", path, filled(&body, 25)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {refused}");
    assert_eq!(refused["errors"], json!({field: [format!("The {field} field nests too deep. Outside of payloads, a request may nest at most 24 lists and objects.")]}), "{path}");
    let (status, taken) = request(app, "POST", path, filled(&body, 24)).await;
    assert!(status.is_success(), "{path}: {status} {taken}");
    taken
}

async fn read(app: &Router, path: &str) -> Value {
    let (status, body) = request(app, "GET", path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{path}: {body}");
    body
}

/// With a larger stack than the Server's 64 MiB: a debug build needs it for a
/// payload with 1,024 levels.
pub(super) fn run<F: Future<Output = ()>>(test: impl FnOnce() -> F + Send + 'static) {
    let stack = 512 * 1024 * 1024;
    std::thread::Builder::new().stack_size(stack).spawn(move || {
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_stack_size(stack).enable_all().build().unwrap().block_on(test())
    }).unwrap().join().unwrap();
}

fn memo(levels: usize) -> Value {
    let note = (0..levels).fold(Payload::Long(1), |inner, _| Payload::Array(vec![inner]));
    json!({"type":"upsert_memo","entries":envelope(Payload::Map([("note".into(), note)].into()))})
}

/// Refuses a memo with 25 levels beside `commands`, then takes one with 24.
async fn change_memo(app: &Router, turn: &Value, commands: &[Value]) {
    let with = |levels| Value::Array([&[memo(levels)], commands].concat());
    let (status, refused) = finish_task(app, turn, with(25)).await;
    assert_eq!((status, &refused["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("workflow_memo_validation_failed")), "{refused}");
    assert_eq!(refused["message"], "The memo's value for note nests more than 24 levels.");
    let (status, taken) = finish_task(app, turn, with(24)).await;
    assert_eq!(status, StatusCode::OK, "{taken}");
}

#[test]
fn every_database_takes_and_returns_the_deepest_json() {
    run(deepest_json);
}

#[test]
fn a_child_and_the_next_run_take_over_the_deepest_memo() {
    run(|| async {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let worker = json!({"worker_id":"unsafe-worker","task_queue":"test","runtime":"php","capabilities":["memo_upserts"],
            "supported_workflow_types":["echo"],"supported_activity_types":[]});
        assert_eq!(request(&app, "POST", "/api/worker/register", worker).await.0, StatusCode::CREATED);
        let input = envelope(Payload::Array(vec![]));
        for id in ["parent", "continued"] {
            let started = request(&app, "POST", "/api/workflows", json!({"workflow_id":id,"workflow_type":"echo","task_queue":"test","input":input})).await;
            assert_eq!(started.0, StatusCode::CREATED, "{}", started.1);
            let turn = unsafe_poll(&app, "workflow").await;
            let next = if id == "parent" {
                json!({"type":"start_child_workflow","workflow_type":"echo","queue":"other","workflow_id":"child","arguments":input})
            } else {
                json!({"type":"continue_as_new"})
            };
            change_memo(&app, &turn, &[next]).await;
        }
        for id in ["parent", "child", "continued"] {
            let run = read(&app, &format!("/api/workflows/{id}")).await;
            assert_eq!(run["memo"], filled(&json!({"note":"nested"}), 25), "{id}");
        }
        assert_eq!(read(&app, "/api/workflows/continued/runs").await["runs"].as_array().unwrap().len(), 2);
        runtime.close().await;
        database.remove().await;
    });
}

async fn deepest_json() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let worker = json!({"worker_id":"unsafe-worker","task_queue":"test","runtime":"php","capabilities":["local_activities","memo_upserts"],
        "supported_workflow_types":["echo"],"supported_activity_types":["activity-echo"]});
    assert_eq!(request(&app, "POST", "/api/worker/register", worker).await.0, StatusCode::CREATED);
    send(&app, "/api/schedules", "memo", json!({"schedule_id":"deep","spec":{"intervals":[{"every":"PT1H"}],"timezone":"UTC"},
        "action":{"workflow_type":"echo","task_queue":"other","input":[]},"memo":{"note":"nested"}})).await;
    read(&app, "/api/schedules/deep").await;
    assert_eq!(request(&app, "DELETE", "/api/schedules/deep", Value::Null).await.0, StatusCode::OK);
    // The input is a payload.
    let input = filled(&json!(["nested"]), 26);
    let started = send(&app, "/api/workflows", "memo", json!({"workflow_id":"run","workflow_type":"echo","task_queue":"test","input":input,"memo":{"note":"nested"}})).await;
    let run = format!("/api/workflows/run/runs/{}", started["run_id"].as_str().unwrap());
    let items = format!("{run}/streams/tokens/items");
    send(&app, &items, "items", json!({"items":[{"payload":"nested"}]})).await;
    assert_eq!(read(&app, &items).await["items"][0]["payload"], filled(&json!("nested"), 21));

    let turn = unsafe_poll(&app, "workflow").await;
    let complete = |turn: &Value| format!("/api/worker/workflow-tasks/{}/complete", turn["task_id"].as_str().unwrap());
    // A memo comes encoded, and the Server stores it as JSON, too.
    change_memo(&app, &turn, &[json!({"type":"schedule_activity","activity_type":"activity-echo",
        "arguments":envelope(Payload::Array(vec![])),"retry_policy":{"max_attempts":1}})]).await;
    let activity = unsafe_poll(&app, "activity").await;
    let claim = |field: &str, value: Value| {
        let mut body = json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"]});
        body[field] = value;
        body
    };
    let path = |end: &str| format!("/api/worker/activity-tasks/{}/{end}", activity["task_id"].as_str().unwrap());
    send(&app, &path("heartbeat"), "details", claim("details", json!({"at":"nested"}))).await;
    send(&app, &path("fail"), "failure.details", claim("failure", json!({"message":"no","type":"Card","details":{"at":"nested"}}))).await;

    let turn = unsafe_poll(&app, "workflow").await;
    let report = json!([{"type":"record_local_activity","activity_type":"local","arguments":envelope(Payload::Array(vec![])),
        "result":envelope(Payload::Null),"outcome":"completed","attempts":[{"attempt_id":"w-1","attempt_number":1,"outcome":"completed","duration_ms":1,
            "heartbeats":[{"elapsed_ms":0,"details":{"at":"nested"}}]}]}, {"type":"complete_workflow","result":envelope(Payload::Null)}]);
    send(&app, &complete(&turn), "commands.0.attempts", completion(&turn, report)).await;
    for view in ["", "/history", "/history/export", "/activities", "/observation"] {
        read(&app, &format!("{run}{view}")).await;
    }
    runtime.close().await;
    database.remove().await;
}

/// A payload of `levels` lists.
fn lists(levels: usize) -> Value {
    envelope((1..levels).fold(Payload::Array(vec![]), |inner, _| Payload::Array(vec![inner])))
}

fn json_lists(levels: usize) -> Value {
    (1..levels).fold(json!([]), |inner, _| json!([inner]))
}

/// Server #2360: a payload may nest deeper than readers of JSON go, so an answer
/// shows such a value only in its envelope.
#[test]
fn a_deep_payload_is_shown_only_in_its_envelope() {
    run(deep_answers);
}

async fn deep_answers() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    query_worker(&app, "worker").await;
    // The test router can't add it to a body that nests this deep.
    let token = runtime.current_registration_token("default", "worker").await.unwrap();
    for (levels, shown) in [(24, json_lists(24)), (25, Value::Null), (1024, Value::Null)] {
        let path = format!("/api/workflows/deep-{levels}");
        let (status, started) = request(&app, "POST", "/api/workflows", json!({"workflow_id":format!("deep-{levels}"),
            "workflow_type":"echo","task_queue":"test","input":lists(levels)})).await;
        assert_eq!(status, StatusCode::CREATED, "{started}");
        let task = poll(&app, "worker", "workflow").await;
        let done = finish_task(&app, &task, json!([{"type":"complete_workflow","result":lists(levels)}])).await;
        assert_eq!(done.0, StatusCode::OK, "{}", done.1);
        let (status, run) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{levels}: {run}");
        for (value, encoded) in [("input", "input_envelope"), ("output", "output_envelope")] {
            assert_eq!((&run[value], &run[encoded]["blob"]), (&shown, &lists(levels)["blob"]), "{levels}: {value}");
        }

        let previews = &run["payload_previews"];
        assert_eq!((&previews["input_omitted"], &previews["output_omitted"]), (&json!(levels > 24), &json!(levels > 24)), "{levels}");

        // The worker sends its answer encoded, some also as JSON.
        for plain in [None, Some(json_lists(levels.min(500)))] {
            let caller = tokio::spawn({
                let (app, path) = (app.clone(), format!("{path}/query/state"));
                let input = json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))});
                async move { request(&app, "POST", &path, input).await }
            });
            let claim = await_query(&app, "worker").await;
            let mut body = json!({"lease_owner":"worker","query_task_attempt":claim["query_task_attempt"],"result_envelope":lists(levels),
                "registration_token":token});
            let complete = format!("/api/worker/query-tasks/{}/complete", claim["query_task_id"].as_str().unwrap());
            if let Some(plain) = plain {
                body["result"] = plain;
                if levels > 24 {
                    let mut alone = body.clone();
                    alone.as_object_mut().unwrap().remove("result_envelope");
                    let refused = request(&app, "POST", &complete, alone).await;
                    assert_eq!((refused.0, &refused.1["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("invalid_query_result")), "{}", refused.1);
                }
            }
            let answered = request(&app, "POST", &complete, body).await;
            assert_eq!(answered.0, StatusCode::OK, "{}", answered.1);
            let (status, answer) = caller.await.unwrap();
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!((&answer["result"], &answer["result_envelope"]), (&shown, &lists(levels)), "{levels}");
        }
    }
}

/// Server #2360: a payload may nest 1,024 levels, but a JSON reader stops far
/// earlier. The timeline shows such a value as it's stored, so the file can be
/// written, read by a tool and imported.
#[test]
fn the_history_of_a_deeply_nested_input_is_exported() {
    run(deep_export);
}

async fn deep_export() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for (levels, shown) in [(24, true), (25, false), (1024, false)] {
        let workflow = format!("nested-{levels}");
        let input = lists(levels);
        let (status, started) = request(&app, "POST", "/api/workflows",
            json!({"workflow_id":workflow,"workflow_type":"echo","task_queue":"test","input":input})).await;
        assert_eq!(status, StatusCode::CREATED, "{started}");
        let path = format!("/api/workflows/{workflow}/runs/{}/history/export", started["run_id"].as_str().unwrap());
        let (status, bundle) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{levels}: {bundle}");
        assert_eq!(bundle["integrity"]["checksum"], super::history_export::checksum(&bundle), "{levels}");
        assert_eq!(bundle["payloads"]["arguments"]["data"], input["blob"], "{levels}");
        let command = bundle["timeline"].as_array().unwrap().iter().map(|entry| &entry["command"])
            .find(|command| command["type"] == "start").expect("the start");
        let value = json_lists(levels);
        assert_eq!(command["payload"], if shown { value } else { input["blob"].clone() }, "{levels}");
        let (_, report) = request(&app, "POST", "/api/workflows/import/embedded-v2", json!({"dry_run":true,"bundle":bundle})).await;
        assert_eq!(report["schema"], "durable-workflow.v2.embedded-v2-import.report", "{levels}: {report}");
    }
}
