//! A value that a workflow passes on may be a reference, whatever the command
//! (Server #2341): each run here ends with a small value that was uploaded and
//! with one over the limit of an inline value. The Server keeps the reference,
//! and retention releases the object with the last run that holds it.
use super::retention::{ns_request, object, upload};
use super::*;

const WORKER: &str = "reference-worker";
const QUEUE: &str = "references";

struct Values<'a> {
    app: &'a Router,
    bytes: usize,
    uploaded: std::cell::RefCell<Vec<Value>>,
}

impl Values<'_> {
    /// Uploads a value of this size and returns its envelope.
    async fn reference(&self, name: &str) -> Value {
        let reference = upload(self.app, "default", &format!("{name}{}", "x".repeat(self.bytes))).await;
        self.uploaded.borrow_mut().push(reference.clone());
        json!({"codec": "avro", "external_payload": reference})
    }

    /// Prunes the runs in this order; the objects go with the last one.
    async fn released_with(&self, root: &std::path::Path, runs: &[&Value]) {
        for (index, run) in runs.iter().enumerate() {
            let (status, pass) = ns_request(self.app, "POST", "/api/system/retention/pass", "default", json!({"run_ids": [run]})).await;
            assert_eq!((status, &pass["results"][0]["outcome"]), (StatusCode::OK, &json!("pruned")), "{pass}");
            let kept = self.uploaded.borrow().iter().filter(|reference| object(root, reference).exists()).count();
            assert_eq!(kept == 0, index + 1 == runs.len(), "{kept} objects after run {index}");
        }
    }
}

async fn worker(app: &Router, method: &str, body: Value) -> Value {
    let (status, reply) = json_request(app, "POST", &format!("/api/worker/{method}"), "worker-token", body).await;
    assert!(status.is_success(), "{method}: {status} {reply}");
    reply
}

async fn start(app: &Router, workflow: &str) -> Value {
    worker(app, "register", json!({"worker_id": WORKER, "task_queue": QUEUE, "runtime": "php",
        "supported_workflow_types": ["echo"], "supported_activity_types": [],
        "capabilities": ["cooperative_cancellation", "prepared_local_activities", "prepared_local_activity_groups"],
        "workflow_command_contracts": {"echo": {"signals": ["go"], "signal_contracts": [{"name": "go",
            "parameters": [{"name": "value", "type": "string", "required": true, "variadic": false,
                "default_available": false, "allows_null": false}]}]}}})).await;
    let (status, run) = json_request(app, "POST", "/api/workflows", "operator-token",
        json!({"workflow_id": workflow, "workflow_type": "echo", "task_queue": QUEUE, "input": []})).await;
    assert_eq!(status, StatusCode::CREATED, "{run}");
    run["run_id"].clone()
}

/// The next task, which is this workflow's.
async fn turn(app: &Router, workflow: &str) -> Value {
    let task = worker(app, "workflow-tasks/poll", json!({"worker_id": WORKER, "task_queue": QUEUE, "timeout_seconds": 0})).await["task"].clone();
    assert_eq!(task["workflow_id"], workflow, "{task}");
    task
}

/// A request about the task that this worker holds.
async fn send(app: &Router, task: &Value, route: &str, fields: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    body.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    json_request(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), "worker-token", body).await
}

async fn accepted(app: &Router, task: &Value, route: &str, fields: Value) -> Value {
    let (status, reply) = send(app, task, route, fields).await;
    assert_eq!(status, StatusCode::OK, "{route}: {reply}");
    reply
}

async fn finish(app: &Router, task: &Value) {
    accepted(app, task, "complete", json!({"commands": [{"type": "complete_workflow", "result": envelope(Payload::Long(1))}]})).await;
}

fn payloads(events: &Value, kind: &str, field: &str) -> Vec<Value> {
    events.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).map(|event| event["payload"][field].clone()).collect()
}

const SIZES: [usize; 2] = [10, 3_000_000];

#[tokio::test]
async fn a_child_and_the_next_run_get_their_arguments_by_reference() {
    for bytes in SIZES {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("objects");
        let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &root).await;
        let values = Values { app: &app, bytes, uploaded: Default::default() };
        let parent = start(&app, "parent").await;
        let (passed, continued) = (values.reference("child").await, values.reference("next").await);
        accepted(&app, &turn(&app, "parent").await, "complete", json!({"commands": [{"type": "start_child_workflow",
            "workflow_type": "echo", "workflow_id": "child", "arguments": passed}]})).await;
        let child = turn(&app, "child").await;
        assert_eq!(child["arguments"], passed);
        finish(&app, &child).await;
        let resumed = turn(&app, "parent").await;
        assert_eq!(payloads(&resumed["history_events"], "ChildWorkflowScheduled", "arguments"), [passed]);
        accepted(&app, &resumed, "complete", json!({"commands": [{"type": "continue_as_new", "arguments": continued}]})).await;
        let next = turn(&app, "parent").await;
        assert_eq!(next["arguments"], continued);
        finish(&app, &next).await;
        assert_eq!(unclaimed(&database).await, 0);
        values.released_with(&root, &[&child["run_id"], &parent, &next["run_id"]]).await;
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn a_signal_to_another_workflow_carries_its_arguments_by_reference() {
    for bytes in SIZES {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("objects");
        let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &root).await;
        let values = Values { app: &app, bytes, uploaded: Default::default() };
        let receiver = start(&app, "receiver").await;
        accepted(&app, &turn(&app, "receiver").await, "complete", json!({"commands": [{"type": "open_signal_wait", "signal_name": "go"}]})).await;
        let sender = start(&app, "sender").await;
        let arguments = values.reference("signal").await;
        accepted(&app, &turn(&app, "sender").await, "complete", json!({"commands": [{"type": "signal_external_workflow",
            "workflow_id": "receiver", "signal_name": "go", "arguments": arguments}]})).await;
        for _ in 0..2 {
            let task = worker(&app, "workflow-tasks/poll", json!({"worker_id": WORKER, "task_queue": QUEUE, "timeout_seconds": 0})).await["task"].clone();
            let (kind, outcomes) = if task["workflow_id"] == "receiver" { ("SignalReceived", 0) } else { ("ExternalSignalRequested", 1) };
            assert_eq!(payloads(&task["history_events"], kind, "arguments"), [arguments.clone()], "{}", task["workflow_id"]);
            assert_eq!(payloads(&task["history_events"], "ExternalSignalDelivered", "outcome").len(), outcomes);
            finish(&app, &task).await;
        }
        assert_eq!(unclaimed(&database).await, 0);
        values.released_with(&root, &[&receiver, &sender]).await;
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn a_prepared_local_activity_takes_its_arguments_and_gives_its_result_by_reference() {
    for bytes in SIZES {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("objects");
        let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &root).await;
        let values = Values { app: &app, bytes, uploaded: Default::default() };
        let run = start(&app, "local").await;
        let task = turn(&app, "local").await;
        let mut arguments = Vec::new();
        for name in ["alone", "first", "second"] {
            arguments.push(values.reference(name).await);
        }
        let group = |kind: &str, index: usize| {
            let entry = json!({"parallel_group_id": "parallel-activities:2:2", "parallel_group_kind": "activity",
                "parallel_group_base_sequence": 2, "parallel_group_size": 2, "parallel_group_index": index});
            let mut command = json!({"type": kind, "activity_type": "greet", "arguments": arguments[index + 1], "parallel_group_path": [entry]});
            command.as_object_mut().unwrap().extend(entry.as_object().unwrap().clone());
            command
        };
        let descriptors = [json!({"type": "record_local_activity", "activity_type": "greet", "arguments": arguments[0]}),
            group("record_local_activity", 0), group("record_local_activity", 1)];
        let mut results = Vec::new();
        for (index, descriptor) in descriptors.iter().enumerate() {
            if index == 1 {
                accepted(&app, &task, "local-activities/checkpoint-group", json!({"checkpoint_id": "group", "start_sequence": 2,
                    "commands": [group("prepare_local_activity", 0), group("prepare_local_activity", 1)]})).await;
            }
            let request = json!({"sequence": index + 1, "worker_attempt_id": format!("attempt-{index}"), "descriptor": descriptor});
            let prepared = accepted(&app, &task, "local-activities/prepare", request.clone()).await;
            assert_eq!(accepted(&app, &task, "local-activities/prepare", request).await["duplicate"], true);
            let result = values.reference(&format!("result {index}")).await;
            let route = format!("local-activities/{}/outcome", prepared["activity_attempt_id"].as_str().unwrap());
            let report = json!({"report": {"outcome": "completed", "result": result}});
            assert_eq!(accepted(&app, &task, &route, report.clone()).await["event_type"], "ActivityCompleted");
            assert_eq!(accepted(&app, &task, &route, report).await["duplicate"], true);
            results.push(result);
        }
        accepted(&app, &task, "complete", json!({"commands": [{"type": "start_timer", "delay_seconds": 0}]})).await;
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let replayed = turn(&app, "local").await;
        let scheduled: Vec<_> = payloads(&replayed["history_events"], "ActivityScheduled", "activity").iter()
            .map(|activity| activity["arguments"].clone()).collect();
        assert_eq!(scheduled, arguments);
        assert_eq!(payloads(&replayed["history_events"], "ActivityCompleted", "result"), results);
        finish(&app, &replayed).await;
        assert_eq!(unclaimed(&database).await, 0);
        values.released_with(&root, &[&run]).await;
        runtime.close().await;
        database.remove().await;
    }
}

/// A stream's item is the one value that stays inline. Over the limit it is
/// refused like any other inline value, and a reference is refused in every
/// form, because nothing would keep its object. The claim goes on.
#[tokio::test]
async fn an_item_of_a_stream_is_inline_and_has_the_limit_of_any_value() {
    let temp = tempfile::tempdir().unwrap();
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &temp.path().join("objects")).await;
    let values = Values { app: &app, bytes: 10, uploaded: Default::default() };
    let run = start(&app, "stream").await;
    let task = turn(&app, "stream").await;
    let append = |item: Value| json!([{"type": "record_side_effect", "result": envelope(Payload::Null), "workflow_stream": {
        "operation": "append", "stream_name": "out", "command_identity": "one", "command_ordinal": 0, "items": [item]}}]);
    let large = append(json!({"payload": envelope(Payload::String("x".repeat(3_000_000)))}));
    let uploaded = values.reference("item").await;
    let references = [json!({"payload_reference": uploaded["external_payload"]}), json!({"payload": uploaded}),
        json!({"payload": {"codec": "avro", "external_storage": {"uri": "s3://bucket/item"}}})];
    let refused: Vec<_> = std::iter::once((large, "invalid_payload_envelope"))
        .chain(references.iter().map(|item| (append(item.clone()), "validation_failed"))).collect();
    for (route, fields) in [("complete", json!({})), ("cancellation-scopes/checkpoint", json!({"checkpoint_id": "c", "start_sequence": 1}))] {
        for (commands, reason) in &refused {
            let mut fields = fields.clone();
            fields["commands"] = commands.clone();
            let (status, refused) = published_schemas::refusing("an item that isn't a value of up to 2 MB", send(&app, &task, route, fields)).await;
            assert_eq!((status, &refused["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!(reason)), "{route}: {refused}");
        }
    }
    let items = format!("/api/workflows/stream/runs/{}/streams/out/items", run.as_str().unwrap());
    for item in references {
        let (status, refused) = json_request(&app, "POST", &items, "operator-token", json!({"items": [item]})).await;
        assert_eq!((status, &refused["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("validation_failed")), "{refused}");
    }
    let fits = append(json!({"payload": envelope(Payload::String("x".repeat(1_500_000)))}));
    accepted(&app, &task, "complete", json!({"commands": [fits[0], {"type": "complete_workflow", "result": envelope(Payload::Null)}]})).await;
    runtime.close().await;
    database.remove().await;
}
