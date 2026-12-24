//! A completion's cost for each command doesn't grow with the number of
//! commands. The tests count statements and the wait events they read, so they
//! don't depend on the machine.
use super::Runtime;
use crate::codec::{Value as Payload, ValueCodec};
use serde_json::{Value, json};

fn envelope(value: Payload) -> Value {
    json!({"codec": "avro", "blob": ValueCodec::new().unwrap().encode(&value).unwrap()})
}

fn commands(kind: &str, count: usize) -> Vec<Value> {
    let activity = || json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))});
    (0..count).flat_map(|index| {
        let open = json!({"type": "open_condition_wait", "condition_key": "k",
            "condition_definition_fingerprint": format!("sha256:{}", "c".repeat(64))});
        match kind {
            "condition" => vec![open],
            "condition that is true" => vec![open, json!({"type": "resolve_condition_wait", "sequence": index + 1})],
            "side effect" => vec![json!({"type": "record_side_effect", "result": envelope(Payload::Null)})],
            "timer" => vec![json!({"type": "start_timer", "delay_seconds": 600})],
            "activity" => vec![activity()],
            _ => {
                let mut member = json!({"parallel_group_id": format!("parallel-activities:1:{count}"), "parallel_group_kind": "activity",
                    "parallel_group_base_sequence": 1, "parallel_group_size": count, "parallel_group_index": index});
                member["parallel_group_path"] = json!([member]);
                member.as_object_mut().unwrap().extend(activity().as_object().unwrap().clone());
                vec![member]
            }
        }
    }).collect()
}

/// The statements and the wait events read by one completion with `count`
/// steps, in a run that also got a few signals.
async fn cost(kind: &str, count: usize) -> (usize, usize) {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(directory.path().join("cost.sqlite").to_str().unwrap(), "test-token".into()).await.unwrap();
    runtime.register(json!({"worker_id": "w", "task_queue": "test", "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
        "workflow_command_contracts": {"echo": {"signals": ["go"], "signal_contracts": [{"name": "go", "parameters": []}]}}})).await.unwrap();
    runtime.start(json!({"workflow_id": "cost", "workflow_type": "echo", "task_queue": "test", "input": envelope(Payload::Array(vec![]))}), None).await.unwrap();
    for _ in 0..count.min(super::arrivals::MESSAGES_PER_TASK) {
        runtime.signal("cost", None, "go", json!({"input": envelope(Payload::Array(vec![]))}), None).await.unwrap();
    }
    let task = runtime.poll(json!({"worker_id": "w", "task_queue": "test", "timeout_seconds": 0}), "workflow", "1.20").await.unwrap()["task"].clone();
    let read = || super::wait_history::ROWS_READ.with(std::cell::Cell::get);
    let before = read();
    let (completed, statements) = super::sql_counts::measure(runtime.complete_workflow(task["task_id"].as_str().unwrap(), json!({"lease_owner": task["lease_owner"],
        "workflow_task_attempt": task["workflow_task_attempt"], "commands": commands(kind, count)}), None, Some("1.20"))).await;
    completed.unwrap();
    let cost = (statements.total(), read() - before);
    runtime.close().await;
    cost
}

#[tokio::test]
async fn a_command_costs_the_same_beside_many_others() {
    for kind in ["condition", "condition that is true", "side effect", "timer", "activity", "activity in a group"] {
        let (ten, twenty, forty) = (cost(kind, 10).await, cost(kind, 20).await, cost(kind, 40).await);
        assert!(ten.0 > 10, "{kind}: the statements are counted: {ten:?}");
        let grows = |ten: usize, twenty: usize, forty: usize| (forty - twenty) > 2 * (twenty - ten) + 2;
        assert!(!grows(ten.0, twenty.0, forty.0), "{kind}: statements {} {} {}", ten.0, twenty.0, forty.0);
        assert!(!grows(ten.1, twenty.1, forty.1), "{kind}: wait events read {} {} {}", ten.1, twenty.1, forty.1);
    }
}
