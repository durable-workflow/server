//! A completion's cost for each command doesn't grow with the number of
//! commands. The tests count statements and the wait events they read, so they
//! don't depend on the machine.
use super::{Runtime, wait_history::{COPIED, ROWS_READ}};
use crate::codec::{Value as Payload, ValueCodec};
use serde_json::{Value, json};
use std::cell::Cell;

fn envelope(value: Payload) -> Value {
    json!({"codec": "avro", "blob": ValueCodec::new().unwrap().encode(&value).unwrap()})
}

/// One of the two members of the race at `base`.
fn racer(base: usize, index: usize, group: &str, kind: &str, mut command: Value) -> Value {
    let member = json!({"parallel_group_id": format!("select-calls:{base}:2"), "parallel_group_kind": group, "parallel_group_mode": "select",
        "parallel_group_base_sequence": base, "parallel_group_size": 2, "parallel_group_index": index, "selection_member_key": format!("m{index}"),
        "selection_member_index": index, "selection_member_base_sequence": base + index, "selection_member_size": 1, "selection_member_kind": kind});
    command.as_object_mut().unwrap().extend(member.as_object().unwrap().clone());
    command["parallel_group_path"] = json!([member]);
    command
}

pub(super) fn commands(kind: &str, count: usize) -> Vec<Value> {
    let activity = || json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))});
    (0..count).flat_map(|index| {
        let open = json!({"type": "open_condition_wait", "condition_key": "k",
            "condition_definition_fingerprint": format!("sha256:{}", "c".repeat(64))});
        match kind {
            "condition" => vec![open],
            "condition that is true" => vec![open, json!({"type": "resolve_condition_wait", "sequence": index + 1})],
            "race with a condition that is true" => {
                let base = 2 * index + 1;
                vec![racer(base, 0, "mixed", "condition", open),
                    racer(base, 1, "mixed", "timer", json!({"type": "start_timer", "delay_seconds": 600})), json!({"type": "resolve_condition_wait", "sequence": base})]
            }
            "race for a signal" => {
                let base = 2 * index + 1;
                ["go", "other"].into_iter().enumerate().map(|(index, name)|
                    racer(base, index, "signal", "signal", json!({"type": "open_signal_wait", "signal_name": name}))).collect()
            }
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

pub(super) async fn runtime(directory: &tempfile::TempDir) -> Runtime {
    let runtime = Runtime::open(directory.path().join("cost.sqlite").to_str().unwrap(), "test-token".into()).await.unwrap();
    runtime.register(json!({"worker_id": "w", "task_queue": "test", "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
        "workflow_command_contracts": {"echo": {"signals": ["go"], "signal_contracts": [{"name": "go", "parameters": []}]}}})).await.unwrap();
    runtime.start(json!({"workflow_id": "cost", "workflow_type": "echo", "task_queue": "test", "input": envelope(Payload::Array(vec![]))}), None).await.unwrap();
    runtime
}

async fn signals(runtime: &Runtime, count: usize) {
    for _ in 0..count.min(super::arrivals::MESSAGES_PER_TASK) {
        runtime.signal("cost", None, "go", json!({"input": envelope(Payload::Array(vec![]))}), None).await.unwrap();
    }
}

async fn poll(runtime: &Runtime) -> Value {
    runtime.poll(json!({"worker_id": "w", "task_queue": "test", "timeout_seconds": 0}), "workflow", "1.20").await.unwrap()["task"].clone()
}

pub(super) async fn complete(runtime: &Runtime, task: &Value, commands: Vec<Value>) {
    runtime.complete_workflow(task["task_id"].as_str().unwrap(), json!({"lease_owner": task["lease_owner"],
        "workflow_task_attempt": task["workflow_task_attempt"], "commands": commands}), None, Some("1.20")).await.unwrap();
}

fn read() -> usize {
    ROWS_READ.with(Cell::get)
}

fn copied() -> usize {
    COPIED.with(Cell::get)
}

/// The statements and the wait events read by one completion with `count`
/// steps, in a run that also got a few signals.
async fn cost(kind: &str, count: usize) -> (usize, usize) {
    let directory = tempfile::tempdir().unwrap();
    let runtime = runtime(&directory).await;
    signals(&runtime, count).await;
    let task = poll(&runtime).await;
    let before = (read(), copied());
    let ((), statements) = super::sql_counts::measure(complete(&runtime, &task, commands(kind, count))).await;
    let cost = (statements.total(), read() - before.0);
    assert_eq!(copied(), before.1, "{kind}: a caller held the run's waits, so all of them were copied");
    runtime.close().await;
    cost
}

#[tokio::test]
async fn a_command_costs_the_same_beside_many_others() {
    for kind in ["condition", "condition that is true", "race with a condition that is true", "race for a signal", "side effect", "timer", "activity",
        "activity in a group"]
    {
        let (ten, twenty, forty) = (cost(kind, 10).await, cost(kind, 20).await, cost(kind, 40).await);
        assert!(ten.0 > 10, "{kind}: the statements are counted: {ten:?}");
        let grows = |ten: usize, twenty: usize, forty: usize| (forty - twenty) > 2 * (twenty - ten) + 2;
        assert!(!grows(ten.0, twenty.0, forty.0), "{kind}: statements {} {} {}", ten.0, twenty.0, forty.0);
        assert!(!grows(ten.1, twenty.1, forty.1), "{kind}: wait events read {} {} {}", ten.1, twenty.1, forty.1);
    }
}

#[tokio::test]
async fn handing_out_signals_does_not_copy_the_waits() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = runtime(&directory).await;
    let task = poll(&runtime).await;
    let count = super::arrivals::MESSAGES_PER_TASK;
    complete(&runtime, &task, commands("race for a signal", count)).await;
    signals(&runtime, count).await;
    let before = copied();
    let task = poll(&runtime).await;
    let applied = task["history_events"].as_array().unwrap().iter().filter(|event| event["event_type"] == "SignalApplied").count();
    assert_eq!((applied, copied() - before), (count, 0));
    runtime.close().await;
}

/// A run's tasks go to all workers of a fleet in turn. That they declare the
/// same is seen without the run's input, and writes nothing.
#[tokio::test]
async fn a_fleet_doesnt_read_the_input_with_every_completion() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = runtime(&directory).await;
    let echo = json!({"signals": ["go"], "signal_contracts": [{"name": "go", "parameters": []}]});
    let input = envelope(Payload::Array(vec![Payload::String("x".repeat(1_000_000))]));
    runtime.start(json!({"workflow_id": "fleet", "workflow_type": "echo", "task_queue": "fleet", "input": input}), None).await.unwrap();
    for worker in 0..10 {
        runtime.register(json!({"worker_id": format!("w{worker}"), "task_queue": "fleet", "runtime": "php", "supported_workflow_types": ["echo"],
            "supported_activity_types": [], "workflow_command_contracts": {"echo": echo}})).await.unwrap();
    }
    for turn in 0..20 {
        if turn > 0 {
            runtime.signal("fleet", None, "go", json!({"input": envelope(Payload::Array(vec![]))}), None).await.unwrap();
        }
        let task = runtime.poll(json!({"worker_id": format!("w{}", turn % 10), "task_queue": "fleet", "timeout_seconds": 0}), "workflow", "1.20")
            .await.unwrap()["task"].clone();
        let ((), statements) = super::sql_counts::measure(complete(&runtime, &task, commands("side effect", 1))).await;
        let contract: Vec<_> = statements.entries().into_iter().filter(|(sql, _)| sql.contains("command_contracts")).collect();
        assert_eq!(statements.count(super::run_describe::STARTED_PAYLOAD_SQL), 0, "turn {turn}: {contract:?}");
        let written = contract.iter().filter(|(sql, _)| !sql.starts_with("SELECT")).count();
        // The worker whose declaration is stored needs one read, the others two.
        let expected = if turn == 10 { (1, 0) } else { (2, usize::from(turn == 0)) };
        assert_eq!((contract.len() - written, written), expected, "turn {turn}: {contract:?}");
    }
    runtime.close().await;
}
