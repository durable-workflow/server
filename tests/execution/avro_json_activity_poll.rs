use super::*;
use durable_workflow_server::codec::OrderedValue;

const CAPABILITY: &str = "avro_json_activity_arguments_v1";
/// Server #1794: the same projection, named for its map-order promise.
const CAPABILITY_V2: &str = "avro_json_activity_arguments_v2";
const DELIVERY: &str = "activity_delivery_release_v1";
const POLL: &str = "/api/worker/activity-tasks/poll";
const REQUEST_ID: &str = "avro-arguments";

async fn register_worker(app: &Router, queue: &str, capabilities: Value) -> Value {
    let (status, reply) = request_protocol(
        app,
        "POST",
        "/api/worker/register",
        json!({"worker_id":"worker","task_queue":queue,"runtime":"rust",
            "supported_workflow_types":["echo"],"supported_activity_types":["act"],
            "capabilities":capabilities}),
        "1.20",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(reply["server_capabilities"].get(CAPABILITY).is_none());
    assert!(reply["server_capabilities"].get(CAPABILITY_V2).is_none());
    reply["registration_token"].clone()
}

async fn poll_delivery(app: &Router, id: &str, token: &Value) -> Value {
    let (status, reply) = request_protocol(
        app,
        "POST",
        POLL,
        json!({"worker_id":"worker","task_queue":"test","timeout_seconds":0,
            "poll_request_id":id,"registration_token":token}),
        "1.20",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    reply
}

async fn capture_binary_rows(database: &TestDatabase) -> (Value, String) {
    let receipts = text_rows(
        database,
        "SELECT request_id,response FROM dw_poll_receipts WHERE kind='activity'",
        "SELECT request_id,response::text FROM dw_poll_receipts WHERE kind='activity'",
        "SELECT request_id,CAST(response AS CHAR) FROM dw_poll_receipts WHERE kind='activity'",
    )
    .await;
    let [(id, receipt)] = receipts.as_slice() else {
        panic!("expected exactly one retained activity poll receipt");
    };
    assert_eq!(id, REQUEST_ID);
    let rows = text_rows(
        database,
        "SELECT id,arguments FROM activity_executions",
        "SELECT id,arguments::text FROM activity_executions",
        "SELECT id,CAST(arguments AS CHAR) FROM activity_executions",
    )
    .await;
    let [(_, arguments)] = rows.as_slice() else {
        panic!("expected exactly one stored activity");
    };
    (serde_json::from_str(receipt).unwrap(), arguments.clone())
}

#[tokio::test]
async fn avro_json_activity_poll_rolls_back_with_the_same_registration_and_delivery() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    // The version 2 flag alone opts in (Server #1794).
    let token = register_worker(&app, "test", json!([DELIVERY, CAPABILITY_V2])).await;
    let (status, discovery) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let started = start(&app, "poll-encoding").await;
    let workflow = poll(&app, "worker", "workflow").await;
    // A map the writer wrote out of key order: its members stay in that order.
    let arguments = json!({"codec":"avro","blob":ValueCodec::new().unwrap().encode_ordered_value(&OrderedValue::Array(vec![
        OrderedValue::Long(i64::MAX),
        OrderedValue::Map(vec![("b".into(), OrderedValue::Long(1)), ("a".into(), OrderedValue::Long(2))]),
    ])).unwrap()});
    let command = json!({"type":"schedule_activity","activity_type":"act",
        "arguments":arguments,"schedule_to_start_timeout":600});
    assert_eq!(
        finish_task(&app, &workflow, json!([command])).await.0,
        StatusCode::OK
    );
    let binary = poll_delivery(&app, REQUEST_ID, &token).await;
    assert_eq!(binary["poll_status"], "leased");
    assert_eq!(binary["task"]["admission_required"], true);
    assert_eq!(binary["task"]["arguments"], arguments);
    let before = capture_binary_rows(&database).await;
    assert_eq!(before.0["arguments"], arguments);
    assert_eq!(Some(before.1.as_str()), arguments["blob"].as_str());
    drop(app);
    runtime.close().await;

    let runtime = database
        .open()
        .await
        .unwrap()
        .with_avro_json_activity_poll(true);
    let app = router(runtime.clone());
    let (status, enabled_discovery) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let mut advertised = discovery["worker_protocol"].clone();
    advertised["server_capabilities"][CAPABILITY] = json!({"supported":true,"version":1});
    advertised["server_capabilities"][CAPABILITY_V2] = json!({"supported":true,"version":2});
    // The object worker answers carry gains the projection too, and so its
    // digest changes (Server #2017).
    advertised["answer_capabilities"][CAPABILITY] = json!({"supported":true,"version":1});
    advertised["answer_capabilities"][CAPABILITY_V2] = json!({"supported":true,"version":2});
    let enabled_digest = &enabled_discovery["worker_protocol"]["answer_capabilities_digest"];
    assert_eq!(*enabled_digest, json!(super::capabilities_digest::digest_of(&enabled_discovery["worker_protocol"]["answer_capabilities"])));
    assert_ne!(*enabled_digest, discovery["worker_protocol"]["answer_capabilities_digest"]);
    advertised["answer_capabilities_digest"] = enabled_digest.clone();
    assert_eq!(enabled_discovery["worker_protocol"], advertised);
    let mut advertised_binary = binary.clone();
    advertised_binary["server_capabilities"][CAPABILITY] = json!({"supported":true,"version":1});
    advertised_binary["server_capabilities"][CAPABILITY_V2] = json!({"supported":true,"version":2});
    let projected = poll_delivery(&app, REQUEST_ID, &token).await;
    assert_eq!(
        projected["task"]["activity_attempt_id"],
        binary["task"]["activity_attempt_id"]
    );
    let envelope = &projected["task"]["arguments"];
    assert_eq!(envelope["codec"], "avro-json");
    let round_trip = ValueCodec::new()
        .unwrap()
        .transcode_avro_json(&serde_json::to_vec(&envelope["value"]).unwrap(), 32 * 1024)
        .unwrap();
    assert_eq!(Some(round_trip.as_str()), arguments["blob"].as_str());
    let entries = &envelope["value"]["value"]["durable_workflow.protocol.ArrayValue"]["items"][1]["value"]
        ["durable_workflow.protocol.MapValue"]["entries"];
    assert_eq!(entries.as_object().unwrap().keys().collect::<Vec<_>>(), ["b", "a"], "stored order");
    for unusable in [Value::Null, json!("malformed")] {
        assert_poll_replay(
            &advertised_binary,
            &poll_delivery(&app, REQUEST_ID, &unusable).await,
            "unusable registration",
        );
    }
    let envelope_budget = serde_json::to_vec(envelope).unwrap().len() - 1;
    let bounded = router(runtime.clone().with_structural_limits(
        durable_workflow_server::runtime::StructuralLimits {
            payload_bytes: Some(envelope_budget),
            ..Default::default()
        },
    ));
    assert_poll_replay(
        &advertised_binary,
        &poll_delivery(&bounded, REQUEST_ID, &token).await,
        "JSON arguments exceed the structural envelope budget",
    );
    drop(bounded);
    assert_eq!(capture_binary_rows(&database).await, before);

    let history = format!(
        "/api/workflows/poll-encoding/runs/{}/history",
        started["run_id"].as_str().unwrap()
    );
    for path in [history.clone(), format!("{history}/export")] {
        let (status, response) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!response.to_string().contains("avro-json"));
    }
    drop(app);
    runtime.close().await;

    let runtime = database
        .open()
        .await
        .unwrap()
        .with_avro_json_activity_poll(false);
    let app = router(runtime.clone());
    assert_poll_replay(
        &binary,
        &poll_delivery(&app, REQUEST_ID, &token).await,
        "binary after disable and reopen",
    );
    assert_eq!(capture_binary_rows(&database).await, before);
    drop(app);
    let app = router(runtime.clone().with_avro_json_activity_poll(true));
    let task = &binary["task"];
    let admit = format!(
        "/api/worker/activity-tasks/{}/admit",
        task["task_id"].as_str().unwrap()
    );
    let (status, _) = request_protocol(
        &app,
        "POST",
        &admit,
        json!({"lease_owner":task["lease_owner"],
        "activity_attempt_id":task["activity_attempt_id"],"registration_token":token}),
        "1.20",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let admitted = poll_delivery(&app, REQUEST_ID, &token).await;
    assert_eq!(
        admitted["task"]["activity_attempt_id"],
        task["activity_attempt_id"]
    );
    assert_eq!(admitted["task"]["arguments"], arguments);
    drop(app);
    runtime.close().await;
    database.remove().await;
}
