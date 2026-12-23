//! One task applies a limited number of messages (5 in a test build), and the
//! next one gets the rest.
use super::Runtime;
use crate::codec::{Value as Payload, ValueCodec};
use serde_json::{Value, json};

fn envelope(value: Payload) -> Value {
    json!({"codec":"avro","blob":ValueCodec::new().unwrap().encode(&value).unwrap()})
}

/// Hands out the run's task, answers it, and returns the ids of the signals
/// that its history names with an event of `kind`.
async fn turn(runtime: &Runtime, command: Value) -> impl Fn(&str) -> Vec<Value> {
    let poll = json!({"worker_id":"w","task_queue":"test","timeout_seconds":0,"history_page_size":1000});
    let task = runtime.poll(poll, "workflow", "1.20").await.unwrap()["task"].clone();
    let body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"commands":[command]});
    runtime.complete_workflow(task["task_id"].as_str().expect("a task is ready"), body, None, Some("1.20")).await.unwrap();
    move |kind| task["history_events"].as_array().unwrap().iter().filter(|event| event["event_type"] == kind)
        .map(|event| event["payload"]["signal_id"].clone()).collect()
}

#[tokio::test]
async fn a_flood_of_signals_arrives_in_order_and_complete() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(directory.path().join("arrivals.sqlite").to_str().unwrap(), "test-token".into()).await.unwrap();
    runtime.register_unversioned(json!({"worker_id":"w","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":[],
        "workflow_command_contracts":{"echo":{"signals":["go"],"signal_contracts":[{"name":"go","parameters":[]}]}}})).await.unwrap();
    runtime.start(json!({"workflow_id":"flood","workflow_type":"echo","task_queue":"test","input":envelope(Payload::Array(vec![]))}), None).await.unwrap();
    for _ in 0..12 {
        runtime.signal("flood", None, "go", json!({"input":envelope(Payload::Array(vec![]))}), None).await.unwrap();
    }
    for applied in [5, 10, 12] {
        let command = if applied < 12 { json!({"type":"start_timer","delay_seconds":600}) } else { json!({"type":"complete_workflow","result":envelope(Payload::Null)}) };
        let signals = turn(&runtime, command).await;
        assert_eq!(signals("SignalReceived").len(), 12);
        assert_eq!(signals("SignalApplied"), signals("SignalReceived")[..applied]);
    }
    runtime.close().await;
}
