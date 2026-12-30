//! A payload with more levels than an SDK decodes is refused wherever it comes in.
use super::message_streams::append;
use super::prepared_local_activities::{PREPARED, descriptor, operate, prepare};
use super::published_schemas::refusing;
use super::task_retry::unsafe_poll;
use super::*;
use base64::Engine;

/// Lists around a null.
fn lists(levels: usize) -> String {
    let frame = [&[0xc3, 0x01, 0xe2, 0xa3, 0x3d, 0xff, 0x55, 0x80, 0x22, 0x37][..], &[12, 2].repeat(levels), &vec![0; levels + 1]].concat();
    base64::engine::general_purpose::STANDARD.encode(frame)
}

fn deep() -> Value {
    // Within a query's limit in bytes.
    json!({"codec":"avro","blob":lists(10_000)})
}

fn merged(body: Value, more: Value) -> Value {
    let (Value::Object(mut body), Value::Object(more)) = (body, more) else { panic!("two objects") };
    body.extend(more);
    Value::Object(body)
}

fn refused(way: &str, field: &str, (status, body): (StatusCode, Value)) {
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{way}: {body}");
    let message = body["errors"][field][0].as_str().unwrap_or_default();
    assert!(message.contains("lists and maps may nest at most 1,024 levels"), "{way}: {body}");
}

async fn setup() -> (TestDatabase, Runtime, Router) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({
        "worker_id":"unsafe-worker","task_queue":"test","runtime":"php",
        "capabilities":["cooperative_cancellation","workflow_updates","message_streams","query_tasks","local_activities",PREPARED],
        "supported_workflow_types":["echo"],"supported_activity_types":["activity-echo"],
        "workflow_command_contracts":{"echo":{"signals":["finish"],"updates":["set"],"queries":["state"],"update_validators":[]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    (database, runtime, app)
}

#[tokio::test]
async fn a_client_s_payload_with_too_many_levels_is_refused() {
    let (database, runtime, app) = setup().await;
    let open = start(&app, "open").await;
    let echo = json!({"workflow_type":"echo","task_queue":"test"});
    let schedule = json!({"schedule_id":"deep","spec":{"intervals":[{"every":"PT1H"}],"timezone":"UTC"},"action":merged(echo.clone(), json!({"input":deep()}))});
    for (path, field, body) in [
        ("/api/workflows", "input.blob", merged(echo.clone(), json!({"workflow_id":"deep","input":deep()}))),
        ("/api/activities", "input.blob", json!({"activity_id":"deep","activity_type":"activity-echo","task_queue":"test","input":deep()})),
        ("/api/workflows/deep/signal-with-start/finish", "input.blob", merged(echo.clone(), json!({"input":deep(),"signal_input":[]}))),
        ("/api/workflows/deep/signal-with-start/finish", "input.blob", merged(echo, json!({"signal_input":deep()}))),
        ("/api/workflows/open/signal/finish", "input.blob", json!({"input":deep()})),
        ("/api/workflows/open/update/set", "input.blob", json!({"input":deep(),"wait_for":"accepted"})),
    ] {
        refused(path, field, request(&app, "POST", path, body).await);
    }
    refused("message", "input.blob", append(&app, "open", "orders", json!({"message_id":"deep","input":deep()})).await);
    let items = format!("/api/workflows/open/runs/{}/streams/tokens/items", open["run_id"].as_str().unwrap());
    refused("stream item", "items.0.payload.blob", request(&app, "POST", &items, json!({"items":[{"payload":deep()}]})).await);
    for (path, body, reason) in [
        ("/api/schedules", schedule, "invalid_schedule_arguments"),
        ("/api/workflows/open/query/state", json!({"input":deep()}), "invalid_query_arguments"),
    ] {
        let (status, body) = request(&app, "POST", path, body).await;
        assert_eq!((status, &body["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!(reason)), "{path}: {body}");
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_worker_s_payload_with_too_many_levels_is_refused() {
    let (database, runtime, app) = setup().await;
    start(&app, "open").await;
    let (status, update) = request(&app, "POST", "/api/workflows/open/update/set", json!({"input":[],"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    let turn = unsafe_poll(&app, "workflow").await;
    let local = |more: Value| merged(json!({"type":"record_local_activity","activity_type":"local","outcome":"completed",
        "arguments":envelope(Payload::Array(vec![])),"result":envelope(Payload::Null),
        "attempts":[{"attempt_id":"w-1","attempt_number":1,"outcome":"completed","duration_ms":1}]}), more);
    let directive = json!({"operation":"append","stream_name":"tokens","command_identity":"one","command_ordinal":0,"items":[{"payload":deep()}]});
    for (field, command) in [
        ("result", json!({"type":"complete_workflow","result":deep()})),
        ("result", json!({"type":"complete_update","update_id":update["update_id"],"result":deep()})),
        ("result", json!({"type":"record_side_effect","result":deep()})),
        ("arguments", json!({"type":"schedule_activity","activity_type":"activity-echo","arguments":deep()})),
        ("arguments", json!({"type":"start_child_workflow","workflow_type":"echo","arguments":deep()})),
        ("arguments", json!({"type":"continue_as_new","arguments":deep()})),
        ("arguments", json!({"type":"signal_external_workflow","workflow_id":"open","signal_name":"finish","arguments":deep()})),
        ("request_payload", json!({"type":"start_service_operation","namespace":"default","endpoint_name":"a","service_name":"b","operation_name":"c","request_payload":deep()})),
        ("entries", json!({"type":"upsert_memo","entries":deep()})),
        ("arguments", local(json!({"arguments":deep()}))),
        ("result", local(json!({"result":deep()}))),
        ("attempts.0.heartbeats.0.details", local(json!({"attempts":[{"attempt_id":"w-1","attempt_number":1,"outcome":"completed","duration_ms":1,
            "heartbeats":[{"elapsed_ms":0,"details":deep()}]}]}))),
    ] {
        let way = format!("{} {field}", command["type"].as_str().unwrap());
        refused(&way, &format!("commands.0.{field}.blob"), finish_task(&app, &turn, json!([command.clone()])).await);
        if ["complete_workflow", "schedule_activity", "record_side_effect"].contains(&command["type"].as_str().unwrap()) {
            let mut text = command;
            text[field] = text[field]["blob"].clone();
            refused(&way, &format!("commands.0.{field}"), refusing("a payload as text", finish_task(&app, &turn, json!([text]))).await);
        }
    }
    let answer = finish_task(&app, &turn, json!([{"type":"record_side_effect","result":envelope(Payload::Null),"workflow_stream":directive}])).await;
    assert_eq!(answer.0, StatusCode::UNPROCESSABLE_ENTITY, "stream directive: {}", answer.1);

    let (_, prepared) = prepare(&app, &turn, 1, "deep", descriptor(json!({"arguments":deep()}))).await;
    assert_eq!((&prepared["prepared"], &prepared["reason"]), (&json!(false), &json!("invalid_local_activity_preparation")), "{prepared}");
    let (status, prepared) = prepare(&app, &turn, 1, "flat", descriptor(json!({"start_to_close_timeout":60}))).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let attempt = &prepared["activity_attempt_id"];
    for (route, fields) in [("heartbeat", json!({"progress":{"details":deep()}})), ("outcome", json!({"report":{"outcome":"completed","result":deep()}}))] {
        let (_, body) = operate(&app, &turn, attempt, route, fields).await;
        assert_eq!(body["reason"], format!("invalid_local_activity_{route}"), "{body}");
    }
    let report = json!({"report":{"outcome":"completed","result":envelope(Payload::Null)}});
    let (status, body) = operate(&app, &turn, attempt, "outcome", report).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_answer_with_too_many_levels_is_refused() {
    let (database, runtime, app) = setup().await;
    start(&app, "open").await;
    let turn = unsafe_poll(&app, "workflow").await;
    let (status, body) = finish_task(&app, &turn, json!([{"type":"schedule_activity","activity_type":"activity-echo","arguments":envelope(Payload::Array(vec![]))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let activity = unsafe_poll(&app, "activity").await;
    let send = async |end: &str, more: Value| {
        let claim = json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"]});
        request(&app, "POST", &format!("/api/worker/activity-tasks/{}/{end}", activity["task_id"].as_str().unwrap()), merged(claim, more)).await
    };
    refused("heartbeat", "details.blob", send("heartbeat", json!({"details":deep()})).await);
    refused("result", "result.blob", send("complete", json!({"result":deep()})).await);
    let (status, body) = send("fail", json!({"failure":{"message":"no","details":deep()}})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // The refused answers changed nothing.
    let (status, body) = send("complete", json!({"result":envelope(Payload::Long(1))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let turn = unsafe_poll(&app, "workflow").await;
    let (status, body) = finish_task(&app, &turn, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let query = tokio::spawn({
        let app = app.clone();
        async move { request(&app, "POST", "/api/workflows/open/query/state", json!({"input":[]})).await }
    });
    let task = await_query(&app, "unsafe-worker").await;
    let answer = async |result: Value| request(&app, "POST", &format!("/api/worker/query-tasks/{}/complete", task["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"query_task_attempt":task["query_task_attempt"],"result_envelope":result})).await;
    let (status, body) = answer(deep()).await;
    assert_eq!((status, &body["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("invalid_query_result")), "{body}");
    assert_eq!(answer(envelope(Payload::Long(1))).await.0, StatusCode::OK);
    assert_eq!(query.await.unwrap().0, StatusCode::OK);
    runtime.close().await;
    database.remove().await;
}

/// An uploaded payload is read up to the limit, for which a debug build needs a
/// larger stack.
#[test]
fn a_payload_with_the_most_levels_is_taken_also_from_storage() {
    let stack = 512 * 1024 * 1024;
    std::thread::Builder::new().stack_size(stack).spawn(move || {
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_stack_size(stack).enable_all().build().unwrap().block_on(most_levels())
    }).unwrap().join().unwrap();
}

async fn most_levels() {
    let (database, runtime, app) = setup().await;
    let temp = tempfile::tempdir().unwrap();
    for (levels, status) in [(1024, StatusCode::CREATED), (1025, StatusCode::UNPROCESSABLE_ENTITY)] {
        for (way, input) in [("inline", json!({"codec":"avro","blob":lists(levels)})), ("stored", offloaded(&app, temp.path(), &lists(levels)).await)] {
            let (answered, body) = request(&app, "POST", "/api/workflows", json!({"workflow_id":format!("{way}-{levels}"),"workflow_type":"echo","task_queue":"test","input":input})).await;
            assert_eq!(answered, status, "{way} {levels}: {body}");
        }
    }
    let turn = unsafe_poll(&app, "workflow").await;
    assert_eq!(turn["arguments"], json!({"codec":"avro","blob":lists(1024)}));
    let result = json!([{"type":"complete_workflow","result":{"codec":"avro","blob":lists(1024)}}]);
    let (status, body) = finish_task(&app, &turn, result).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let path = format!("/api/workflows/{}/runs/{}", turn["workflow_id"].as_str().unwrap(), turn["run_id"].as_str().unwrap());
    for view in ["", "/history", "/activities"] {
        // Not read as JSON: a preview shows the value itself, deeper than the test's parser reads.
        let shown = app.clone().oneshot(Request::builder().uri(format!("{path}{view}")).header("authorization", "Bearer test-token")
            .header("x-namespace", "default").header("x-durable-workflow-control-plane-version", "2").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(shown.status(), StatusCode::OK, "{view}");
    }
    runtime.close().await;
    database.remove().await;
}
