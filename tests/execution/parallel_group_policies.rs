//! Explicit parallel group failure policies (.github#232, contract version 1).
//! Native records an admitted policy in every frame of each member, keeps it
//! across replay and a cold reopen, and refuses a malformed, inconsistent or
//! unsupported policy before any write. The shared vectors come from
//! `conformance/parallel-groups/fixtures-v1.json` in durable-workflow/.github.
use super::*;

const FIXTURES: &str = include_str!("../Fixtures/parallel-group-policy-fixtures-v1.json");
const FLAG: &str = "parallel_group_policies";

fn fixtures() -> Value {
    serde_json::from_str(FIXTURES).unwrap()
}

fn affinity() -> Value {
    let entry = json!({"supported": false, "minimum_protocol_version": "1.18"});
    json!({"local_activities": entry, "worker_sessions": entry, "sticky_execution": entry})
}

/// A registration body as an SDK sends it, with the fixture's flag and
/// descriptor placement merged over a complete affinity manifest.
fn registration(worker: &str, declared: &Value) -> Value {
    let mut body = json!({"worker_id": worker, "task_queue": "test", "runtime": "python",
        "supported_workflow_types": ["echo"], "supported_activity_types": ["echo_activity"],
        "capability_manifest": affinity()});
    for (field, value) in declared.as_object().unwrap() {
        match (field.as_str(), value) {
            ("capability_manifest", Value::Object(entries)) => {
                for (name, entry) in entries {
                    body["capability_manifest"][name] = entry.clone();
                }
            }
            _ => body[field] = value.clone(),
        }
    }
    body
}

async fn register_declared(app: &Router, worker: &str, declared: &Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", "/api/worker/register", registration(worker, declared), "1.20").await
}

async fn register_policies(app: &Router, worker: &str, policies: Option<&[&str]>) {
    let declared = match policies {
        Some(policies) => json!({"capabilities": [FLAG],
            "capability_manifest": {(FLAG): {"supported": true, "version": 1, "policies": policies}}}),
        None => json!({}),
    };
    let (status, body) = register_declared(app, worker, &declared).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

fn frame(base: i64, size: i64, index: i64, policy: Option<&str>) -> Value {
    let mut frame = json!({"parallel_group_id": format!("parallel-activities:{base}:{size}"),
        "parallel_group_kind": "activity", "parallel_group_base_sequence": base,
        "parallel_group_size": size, "parallel_group_index": index});
    if let Some(policy) = policy {
        frame["parallel_group_policy"] = json!(policy);
    }
    frame
}

/// One member: the innermost frame flattened, then the path, as SDKs write it.
fn member(index: i64, path: Vec<Value>) -> Value {
    let mut command = json!({"type": "schedule_activity", "activity_type": "echo_activity",
        "arguments": envelope(Payload::Array(vec![Payload::Long(index)]))});
    for (field, value) in path.last().unwrap().as_object().unwrap() {
        command[field] = value.clone();
    }
    command["parallel_group_path"] = json!(path);
    command
}

fn group(policies: &[Option<&str>]) -> Value {
    let size = policies.len() as i64;
    json!(policies.iter().enumerate()
        .map(|(index, policy)| member(index as i64, vec![frame(1, size, index as i64, *policy)]))
        .collect::<Vec<_>>())
}

async fn fail_activity(app: &Router, task: &Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/worker/activity-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "activity_attempt_id": task["activity_attempt_id"],
            "failure": {"type": "RuntimeException", "message": "higher position failed first", "non_retryable": true}})).await
}

async fn complete_activity(app: &Router, task: &Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/worker/activity-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "activity_attempt_id": task["activity_attempt_id"],
            "result": envelope(Payload::String("late-loser".into()))})).await
}

fn assert_recorded_policy(event: &Value, policy: &str) {
    let payload = &event["payload"];
    assert_eq!(payload["parallel_group_policy"], policy, "{event}");
    let path = payload["parallel_group_path"].as_array().unwrap();
    assert!(path.iter().all(|frame| frame["parallel_group_policy"] == policy), "{event}");
}

#[tokio::test]
async fn explicit_propagate_is_recorded_per_frame_and_survives_a_cold_reopen() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    register_policies(&app, "policy-worker", Some(&["propagate"])).await;
    let run = start(&app, "explicit-propagate").await;
    let initial = poll(&app, "policy-worker", "workflow").await;
    let commands = group(&[Some("propagate"), Some("propagate")]);
    let admitted = finish_task(&app, &initial, commands.clone()).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    assert_eq!(finish_task(&app, &initial, commands).await.1["recorded"], false);
    let original = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let scheduled: Vec<_> = original.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "ActivityScheduled").collect();
    assert_eq!(scheduled.len(), 2);
    for event in &scheduled {
        assert_recorded_policy(event, "propagate");
    }
    drop(app);
    first.close().await;

    // A fresh pool reads the policy back from the stored rows and history.
    let second = database.open().await.unwrap();
    let app = router(second.clone());
    let slow = poll(&app, "policy-worker", "activity").await;
    let fast = poll(&app, "policy-worker", "activity").await;
    assert_eq!(slow["activity_execution_id"], scheduled[0]["payload"]["activity_execution_id"]);
    assert_eq!(fast["activity_execution_id"], scheduled[1]["payload"]["activity_execution_id"]);
    // The first recorded failure wakes the workflow without waiting for the
    // open sibling. That task takes a later sibling's result along.
    let failed = fail_activity(&app, &fast).await;
    assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
    let late = complete_activity(&app, &slow).await;
    assert_eq!(late.0, StatusCode::OK, "{}", late.1);
    assert_eq!(late.1["next_task_id"], failed.1["next_task_id"], "{}", late.1);
    let resumed = poll(&app, "policy-worker", "workflow").await;
    assert!(resumed.is_object(), "the first failure wakes the workflow");
    let delivered = resumed["history_events"].as_array().unwrap();
    let failure = delivered.iter().find(|event| event["event_type"] == "ActivityFailed").unwrap();
    assert_recorded_policy(failure, "propagate");
    for event in delivered.iter().filter(|event| event["event_type"] == "ActivityScheduled") {
        assert_recorded_policy(event, "propagate");
    }
    let finished = finish_task(&app, &resumed, json!([{"type": "fail_workflow",
        "message": "higher position failed first"}])).await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    assert!(poll(&app, "policy-worker", "workflow").await.is_null());
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(&history.as_array().unwrap()[..original.as_array().unwrap().len()], original.as_array().unwrap());
    let checked = assert_policy_on_every_group_event(&history, "propagate");
    for kind in ["ActivityScheduled", "ActivityStarted", "ActivityFailed", "ActivityCompleted"] {
        assert!(checked.iter().any(|checked| checked == kind), "{kind} was not checked: {checked:?}");
    }
    second.close().await;
    database.remove().await;
}

/// A three-member group whose first two members form a nested group.
fn nested(outer: Option<&str>, inner: Option<&str>) -> Value {
    json!((0..2)
        .map(|index| member(index, vec![frame(1, 3, index, outer), frame(1, 2, index, inner)]))
        .chain(std::iter::once(member(2, vec![frame(1, 3, 2, outer)])))
        .collect::<Vec<_>>())
}

/// The batch a contract refusal vector describes, or a native-only case.
fn refused_batches() -> Vec<(String, Value)> {
    let mut cases = Vec::new();
    for vector in fixtures()["refusal_vectors"].as_array().unwrap() {
        let id = vector["id"].as_str().unwrap().to_owned();
        let batch = match id.as_str() {
            "unknown-policy" | "null-policy" => {
                let policy = vector["policy"].clone();
                let mut batch = group(&[Some("propagate"), Some("propagate")]);
                for command in batch.as_array_mut().unwrap() {
                    command["parallel_group_policy"] = policy.clone();
                    command["parallel_group_path"][0]["parallel_group_policy"] = policy.clone();
                }
                batch
            }
            "inconsistent-member-policy" => {
                let policies: Vec<_> = vector["member_policies"].as_array().unwrap().iter()
                    .map(|policy| policy.as_str()).collect();
                group(&policies)
            }
            "cancel-remaining-wait-cancellation-member" => {
                let policy = vector["policy"].as_str().unwrap();
                let mut batch = group(&[Some(policy), Some(policy)]);
                batch[0]["cancellation_policy"] = vector["member_cancellation_policy"].clone();
                batch
            }
            "cancel-remaining-wait-cancellation-child" => {
                let policy = vector["policy"].as_str().unwrap();
                let mut wait = child_command(0);
                wait["cancellation_policy"] = vector["member_cancellation_policy"].clone();
                json!([child_member(0, 2, policy, wait), child_member(1, 2, policy, child_command(1))])
            }
            "policy-on-select-frame" => {
                let mut batch = json!([]);
                for (index, kind) in ["activity", "timer"].into_iter().enumerate() {
                    let mut entry = json!({"parallel_group_id": "select-calls:1:2", "parallel_group_kind": "mixed",
                        "parallel_group_mode": vector["parallel_group_mode"], "parallel_group_base_sequence": 1,
                        "parallel_group_size": 2, "parallel_group_index": index, "selection_member_key": kind,
                        "selection_member_index": index, "selection_member_base_sequence": 1 + index,
                        "selection_member_size": 1, "selection_member_kind": kind,
                        "parallel_group_policy": vector["parallel_group_policy"]});
                    let mut command = if kind == "activity" {
                        json!({"type": "schedule_activity", "activity_type": "echo_activity",
                            "arguments": envelope(Payload::Array(vec![]))})
                    } else {
                        json!({"type": "start_timer", "delay_seconds": 60})
                    };
                    for (field, value) in entry.as_object().unwrap() {
                        command[field] = value.clone();
                    }
                    entry.as_object_mut().unwrap().remove("parallel_group_policy");
                    command["parallel_group_path"] = json!([entry]);
                    batch.as_array_mut().unwrap().push(command);
                }
                // Both the frame and the flattened field are refused.
                let mut framed = batch.clone();
                for command in framed.as_array_mut().unwrap() {
                    command.as_object_mut().unwrap().remove("parallel_group_policy");
                    command["parallel_group_path"][0]["parallel_group_policy"] = vector["parallel_group_policy"].clone();
                }
                cases.push((format!("{id}/frame"), framed));
                batch
            }
            // Native now admits all three known producer policies. The
            // replacement worker's refusal belongs to the routing fence.
            "unsupported-selected-policy" | "missing-producer-capability" | "legacy-replacement-worker" => continue,
            other => panic!("unmapped refusal vector {other}"),
        };
        cases.push((id, batch));
    }
    let mut native = vec![
        ("empty-policy", group(&[Some(""), Some("")])),
        ("mixed-presence", group(&[Some("propagate"), None])),
    ];
    let mut numeric = group(&[Some("propagate"), Some("propagate")]);
    for command in numeric.as_array_mut().unwrap() {
        command["parallel_group_policy"] = json!(1);
        command["parallel_group_path"][0]["parallel_group_policy"] = json!(1);
    }
    native.push(("numeric-policy", numeric));
    let mut flattened_only = group(&[None, None]);
    let mut frame_only = group(&[Some("propagate"), Some("propagate")]);
    for index in 0..2 {
        flattened_only[index]["parallel_group_policy"] = json!("propagate");
        frame_only[index].as_object_mut().unwrap().remove("parallel_group_policy");
    }
    native.push(("flattened-without-frame", flattened_only));
    native.push(("frame-without-flattened", frame_only));
    native.push(("policy-without-group", json!([{"type": "schedule_activity", "activity_type": "echo_activity",
        "arguments": envelope(Payload::Array(vec![])), "parallel_group_policy": "propagate"}])));
    // Nested frames record one policy, or none, until mixed composition is qualified.
    native.push(("nested-explicit-over-legacy", nested(Some("propagate"), None)));
    native.push(("nested-legacy-over-explicit", nested(None, Some("propagate"))));
    native.push(("nested-mixed-explicit", nested(Some("propagate"), Some("settle"))));
    let mut not_a_member = group(&[None, None]);
    not_a_member.as_array_mut().unwrap().push(json!({"type": "complete_workflow",
        "result": envelope(Payload::Null), "parallel_group_policy": "propagate"}));
    native.push(("policy-on-terminal-command", not_a_member));
    cases.extend(native.into_iter().map(|(id, batch)| (id.to_owned(), batch)));
    cases
}

#[tokio::test]
async fn malformed_inconsistent_or_unqualified_member_policies_are_refused_before_any_write() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_policies(&app, "policy-worker", Some(&["propagate", "cancel_remaining", "settle"])).await;
    let run = start(&app, "refused-policies").await;
    let initial = poll(&app, "policy-worker", "workflow").await;
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let cases = refused_batches();
    for required in ["unknown-policy", "null-policy", "inconsistent-member-policy", "cancel-remaining-wait-cancellation-member",
        "cancel-remaining-wait-cancellation-child", "policy-on-select-frame", "policy-on-select-frame/frame"] {
        assert!(cases.iter().any(|(id, _)| id == required), "{required}");
    }
    for (id, commands) in cases {
        let refused = finish_task(&app, &initial, commands).await;
        assert!(matches!(refused.0, StatusCode::UNPROCESSABLE_ENTITY | StatusCode::CONFLICT), "{id}: {}", refused.1);
        // The normalizer's field checks, group validation or policy admission.
        assert!(matches!(refused.1["reason"].as_str(), Some("validation_failed" | "development_parallel_group_unqualified"
            | "parallel_group_policy_not_supported" | "parallel_group_wait_cancellation_unqualified")), "{id}: {}", refused.1);
        assert_ne!(refused.1["recorded"], true, "{id}: {}", refused.1);
        if matches!(id.as_str(), "cancel-remaining-wait-cancellation-member" | "cancel-remaining-wait-cancellation-child") {
            assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{id}");
            assert_eq!(refused.1["reason"], "parallel_group_wait_cancellation_unqualified", "{id}: {}", refused.1);
        }
        assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, before, "{id}");
        assert!(poll(&app, "policy-worker", "activity").await.is_null(), "{id}");
    }
    // The original lease still admits the same group without a policy, so a
    // refused policy was never recorded as legacy.
    let legacy = finish_task(&app, &initial, group(&[None, None])).await;
    assert_eq!(legacy.0, StatusCode::OK, "{}", legacy.1);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    for event in history.as_array().unwrap().iter().filter(|event| event["event_type"] == "ActivityScheduled") {
        assert!(event["payload"].get("parallel_group_policy").is_none(), "{event}");
        assert!(event["payload"]["parallel_group_path"][0].get("parallel_group_policy").is_none(), "{event}");
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_worker_without_the_selected_policy_cannot_admit_it() {
    for (worker, policies) in [("legacy-worker", None), ("settle-only-worker", Some(&["settle"][..]))] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        register_policies(&app, worker, policies).await;
        let run = start(&app, "worker-policy").await;
        let task = poll(&app, worker, "workflow").await;
        let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let refused = finish_task(&app, &task, group(&[Some("propagate"), Some("propagate")])).await;
        assert_eq!(refused.0, StatusCode::CONFLICT, "{worker}: {}", refused.1);
        assert_eq!(refused.1["reason"], "parallel_group_policy_not_supported", "{worker}: {}", refused.1);
        assert_eq!((refused.1["unsupported_by"].clone(), refused.1["parallel_group_policy"].clone()),
            (json!("worker"), json!("propagate")), "{worker}: {}", refused.1);
        assert_eq!(refused.1["worker_id"], worker);
        assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, before, "{worker}");
        assert!(poll(&app, worker, "activity").await.is_null(), "{worker}");
        // The same worker keeps admitting legacy groups.
        assert_eq!(finish_task(&app, &task, group(&[None, None])).await.0, StatusCode::OK, "{worker}");
        runtime.close().await;
        database.remove().await;
    }
}

/// The contract's registration expectations. Claim eligibility and the held
/// poll vector belong to the routing fence.
#[tokio::test]
async fn contract_registration_vectors_accept_or_refuse_before_any_write() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = published_schemas::checked(durable_workflow_server::runtime::router(runtime.clone()));
    for (offset, vector) in fixtures()["registration_claim_vectors"].as_array().unwrap().iter().enumerate() {
        let Some(declared) = vector.get("registration") else { continue };
        let id = vector["id"].as_str().unwrap();
        let worker = format!("vector-worker-{offset}");
        let (status, body) = if vector["expected"]["registration"] == "refused" {
            published_schemas::refusing("refused registration vector", register_declared(&app, &worker, declared)).await
        } else {
            register_declared(&app, &worker, declared).await
        };
        let (described_status, described) = request(&app, "GET", &format!("/api/workers/{worker}"), Value::Null).await;
        match vector["expected"]["registration"].as_str().unwrap() {
            "accepted" => {
                assert_eq!(status, StatusCode::CREATED, "{id}: {body}");
                assert_eq!(described_status, StatusCode::OK, "{id}: {described}");
                let stored = &described["capability_manifest"][FLAG];
                match vector["expected"].get("stored_descriptor") {
                    Some(descriptor) => assert_eq!(stored, descriptor, "{id}: {described}"),
                    None if declared["capabilities"].as_array().unwrap().is_empty() => assert!(stored.is_null(), "{id}"),
                    None => assert_eq!(stored, &declared["capability_manifest"][FLAG], "{id}"),
                }
            }
            "refused" => {
                assert_eq!(status, StatusCode::CONFLICT, "{id}: {body}");
                assert_eq!(body["registered"], false, "{id}: {body}");
                assert_eq!(vector["expected"]["writes"], false, "{id}");
                assert_eq!(described_status, StatusCode::NOT_FOUND, "{id}: {described}");
            }
            other => panic!("{id}: {other}"),
        }
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn uniform_nested_propagate_is_recorded_in_every_frame() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_policies(&app, "policy-worker", Some(&["propagate"])).await;
    let run = start(&app, "nested-propagate").await;
    let task = poll(&app, "policy-worker", "workflow").await;
    let admitted = finish_task(&app, &task, nested(Some("propagate"), Some("propagate"))).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let scheduled: Vec<_> = history.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "ActivityScheduled").collect();
    assert_eq!(scheduled.iter().map(|event| event["payload"]["parallel_group_path"].as_array().unwrap().len())
        .collect::<Vec<_>>(), [2, 2, 1]);
    for event in scheduled {
        assert_recorded_policy(event, "propagate");
        // The flattened fields repeat the innermost frame.
        let innermost = event["payload"]["parallel_group_path"].as_array().unwrap().last().unwrap();
        assert_eq!(event["payload"]["parallel_group_id"], innermost["parallel_group_id"]);
    }
    runtime.close().await;
    database.remove().await;
}

/// Every event that names a group carries `policy` at the top level and in
/// every path frame. Returns the event types checked, for coverage asserts.
fn assert_policy_on_every_group_event(history: &Value, policy: &str) -> Vec<String> {
    let mut checked = Vec::new();
    for event in history.as_array().unwrap() {
        let payload = &event["payload"];
        let grouped = ["parallel_group_id", "parallel_group_kind", "parallel_group_path"]
            .iter().any(|field| payload.get(*field).is_some_and(|value| !value.is_null()));
        if !grouped {
            continue;
        }
        assert_recorded_policy(event, policy);
        assert!(!payload["parallel_group_path"].as_array().unwrap().is_empty(), "{event}");
        checked.push(event["event_type"].as_str().unwrap().to_owned());
    }
    checked
}

fn timer_kind(event: &Value) -> &str {
    event["payload"]["timer_kind"].as_str().unwrap_or("member")
}

async fn wait_for_history(app: &Router, run: &Value, done: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
            if done(&history) {
                return history;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }).await.expect("history reaches the expected state")
}

fn has(history: &Value, kind: &str, timer: Option<&str>) -> bool {
    history.as_array().unwrap().iter()
        .any(|event| event["event_type"] == kind && timer.is_none_or(|timer| timer_kind(event) == timer))
}

fn mixed(index: i64, size: i64, policy: &str, mut command: Value) -> Value {
    let frame = json!({"parallel_group_id": format!("parallel-calls:1:{size}"), "parallel_group_kind": "mixed",
        "parallel_group_base_sequence": 1, "parallel_group_size": size, "parallel_group_index": index,
        "parallel_group_policy": policy});
    for (field, value) in frame.as_object().unwrap() {
        command[field] = value.clone();
    }
    command["parallel_group_path"] = json!([frame]);
    command
}

// An activity, a timer and a condition wait with its timeout timer in one
// explicit group: each member's opening, progress and close, the
// condition's satisfaction and its cancelled timeout all keep the policy.
#[tokio::test]
async fn every_event_of_a_mixed_group_with_a_condition_member_keeps_the_policy() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_policies(&app, "policy-worker", Some(&["propagate"])).await;
    let run = start(&app, "mixed-policy").await;
    let task = poll(&app, "policy-worker", "workflow").await;
    let commands = json!([
        mixed(0, 3, "propagate", json!({"type": "schedule_activity", "activity_type": "echo_activity",
            "arguments": envelope(Payload::Array(vec![]))})),
        mixed(1, 3, "propagate", json!({"type": "start_timer", "delay_seconds": 1})),
        mixed(2, 3, "propagate", json!({"type": "open_condition_wait", "condition_key": "approval", "timeout_seconds": 600})),
    ]);
    let admitted = finish_task(&app, &task, commands).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    let activity = poll(&app, "policy-worker", "activity").await;
    let completed = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
        json!({"lease_owner": activity["lease_owner"], "activity_attempt_id": activity["activity_attempt_id"],
            "result": envelope(Payload::Null)})).await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    wait_for_history(&app, &run, |history| has(history, "TimerFired", Some("member"))).await;
    still_waiting(&app, &poll(&app, "policy-worker", "workflow").await).await;
    let (status, body) = request(&app, "POST", "/api/workflows/mixed-policy/signal/approve", json!([])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let resumed = poll(&app, "policy-worker", "workflow").await;
    assert!(resumed["task_id"].is_string(), "{resumed}");
    // The worker replays the policy on every delivered group event.
    assert_policy_on_every_group_event(&resumed["history_events"], "propagate");
    let finished = finish_task(&app, &resumed, json!([{"type": "resolve_condition_wait", "sequence": 3},
        {"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let checked = assert_policy_on_every_group_event(&history, "propagate");
    for kind in ["ActivityScheduled", "ActivityStarted", "ActivityCompleted", "TimerScheduled", "TimerFired",
        "ConditionWaitOpened", "ConditionWaitSatisfied", "TimerCancelled"] {
        assert!(checked.iter().any(|checked| checked == kind), "{kind} was not checked: {checked:?}");
    }
    assert!(has(&history, "TimerScheduled", Some("condition_timeout")) && has(&history, "TimerCancelled", Some("condition_timeout")),
        "{history}");
    runtime.close().await;
    database.remove().await;
}

fn condition_member(index: i64, mut command: Value) -> Value {
    let frame = json!({"parallel_group_id": "parallel-calls:1:2", "parallel_group_kind": "condition",
        "parallel_group_base_sequence": 1, "parallel_group_size": 2, "parallel_group_index": index,
        "parallel_group_policy": "propagate"});
    for (field, value) in frame.as_object().unwrap() {
        command[field] = value.clone();
    }
    command["parallel_group_path"] = json!([frame]);
    command
}

// Condition members whose timeouts fire record the scheduled and fired
// timeout timers with the policy.
#[tokio::test]
async fn condition_timeouts_in_an_explicit_group_keep_the_policy() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_policies(&app, "policy-worker", Some(&["propagate"])).await;
    let run = start(&app, "condition-timeouts").await;
    let task = poll(&app, "policy-worker", "workflow").await;
    let condition = |index: i64| condition_member(index,
        json!({"type": "open_condition_wait", "condition_key": format!("key-{index}"), "timeout_seconds": 1}));
    let admitted = finish_task(&app, &task, json!([condition(0), condition(1)])).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    let fired = |history: &Value| history.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "TimerFired" && timer_kind(event) == "condition_timeout").count();
    let history = wait_for_history(&app, &run, |history| fired(history) == 2).await;
    let checked = assert_policy_on_every_group_event(&history, "propagate");
    for kind in ["ConditionWaitOpened", "TimerScheduled", "TimerFired"] {
        assert!(checked.iter().any(|checked| checked == kind), "{kind} was not checked: {checked:?}");
    }
    let resumed = poll(&app, "policy-worker", "workflow").await;
    assert!(resumed["task_id"].is_string(), "the group wakes once both members closed: {resumed}");
    assert_policy_on_every_group_event(&resumed["history_events"], "propagate");
    runtime.close().await;
    database.remove().await;
}

// A child group: scheduling, start and each child's failure or completion in
// the parent's history keep the policy.
#[tokio::test]
async fn every_parent_event_of_an_explicit_child_group_keeps_the_policy() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_policies(&app, "policy-worker", Some(&["propagate"])).await;
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id": "child-worker",
        "task_queue": "children", "runtime": "php", "supported_workflow_types": ["child"], "supported_activity_types": []})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let run = start(&app, "child-policy").await;
    let task = poll(&app, "policy-worker", "workflow").await;
    let commands = json!((0..2).map(|index| {
        let frame = json!({"parallel_group_id": "parallel-children:1:2", "parallel_group_kind": "child",
            "parallel_group_base_sequence": 1, "parallel_group_size": 2, "parallel_group_index": index,
            "parallel_group_policy": "propagate"});
        let mut command = child_command(index);
        command["queue"] = json!("children");
        for (field, value) in frame.as_object().unwrap() {
            command[field] = value.clone();
        }
        command["parallel_group_path"] = json!([frame]);
        command
    }).collect::<Vec<_>>());
    let admitted = finish_task(&app, &task, commands).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    let child_poll = || async {
        let (status, body) = request(&app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id": "child-worker", "task_queue": "children", "timeout_seconds": 0})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["task"].clone()
    };
    let (first, second) = (child_poll().await, child_poll().await);
    let failed = finish_task(&app, &first, json!([{"type": "fail_workflow", "message": "child failed"}])).await;
    assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
    let done = finish_task(&app, &second, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(done.0, StatusCode::OK, "{}", done.1);
    let resumed = poll(&app, "policy-worker", "workflow").await;
    assert!(resumed["task_id"].is_string(), "{resumed}");
    assert_policy_on_every_group_event(&resumed["history_events"], "propagate");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let checked = assert_policy_on_every_group_event(&history, "propagate");
    for kind in ["ChildWorkflowScheduled", "ChildRunFailed", "ChildRunCompleted"] {
        assert!(checked.iter().any(|checked| checked == kind), "{kind} was not checked: {checked:?}");
    }
    runtime.close().await;
    database.remove().await;
}

/// A run whose retained history records `required` (one closed two-member
/// group per policy, or one legacy group) and whose next workflow task is
/// ready. The authoring worker is then silent, so only later workers count.
async fn retained_run(database: &TestDatabase, app: &Router, workflow: &str, required: &[&str]) -> Value {
    register_policies(app, "author", Some(&["propagate", "settle"])).await;
    let run = start(app, workflow).await;
    let task = poll(app, "author", "workflow").await;
    let policies: Vec<Option<&str>> = if required.is_empty() { vec![None] } else { required.iter().map(|policy| Some(*policy)).collect() };
    let commands = json!(policies.iter().enumerate().flat_map(|(group, policy)| (0..2).map(move |index| {
        member(index, vec![frame(1 + 2 * group as i64, 2, index, *policy)])
    })).collect::<Vec<_>>());
    let admitted = finish_task(app, &task, commands).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    for _ in 0..2 * policies.len() {
        let activity = poll(app, "author", "activity").await;
        assert_eq!(complete_activity(app, &activity).await.0, StatusCode::OK);
    }
    database.execute("UPDATE workflow_worker_registrations SET last_heartbeat_at='2000-01-01 00:00:00' WHERE worker_id='author'").await;
    run
}

async fn policy_findings(app: &Router, workflow: &str) -> Vec<Value> {
    let (status, debug) = request(app, "GET", &format!("/api/workflows/{workflow}/debug"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{debug}");
    debug["findings"].as_array().unwrap().iter()
        .filter(|finding| finding["code"] == "parallel_group_policy_worker_unavailable").cloned().collect()
}

/// The contract's claim vectors: a worker leases a workflow task only when
/// its registered descriptor lists every policy the run's retained history
/// records. Otherwise the run waits, with a visible reason, for one that does.
#[tokio::test]
async fn contract_claim_vectors_route_explicit_runs_to_registered_workers() {
    let mut ran = 0;
    for vector in fixtures()["registration_claim_vectors"].as_array().unwrap() {
        let (Some(declared), Some(claim)) = (vector.get("registration"), vector["expected"]["claim"].as_str()) else { continue };
        let id = vector["id"].as_str().unwrap();
        let required: Vec<&str> = vector["run_required_policies"].as_array().unwrap().iter().map(|policy| policy.as_str().unwrap()).collect();
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let workflow = format!("claim-{id}");
        let run = retained_run(&database, &app, &workflow, &required).await;
        let (status, body) = register_declared(&app, "vector-worker", declared).await;
        assert_eq!(status, StatusCode::CREATED, "{id}: {body}");
        let task = poll(&app, "vector-worker", "workflow").await;
        match claim {
            "eligible" => {
                assert_eq!(task["run_id"], run["run_id"], "{id}: {task}");
                assert!(policy_findings(&app, &workflow).await.is_empty(), "{id}");
            }
            "ineligible" => {
                assert!(task.is_null(), "{id}: {task}");
                assert_eq!(vector["expected"]["run"], "waiting", "{id}");
                let findings = policy_findings(&app, &workflow).await;
                assert_eq!(findings.len(), 1, "{id}: {findings:?}");
                assert_eq!(findings[0]["required_parallel_group_policies"], json!(required), "{id}");
                assert_eq!(findings[0]["active_workflow_type_worker_count"], 1, "{id}");
                // The task waited: a worker that registers every recorded
                // policy leases it, and the reason clears.
                register_policies(&app, "capable-worker", Some(&["propagate", "cancel_remaining", "settle"])).await;
                let leased = poll(&app, "capable-worker", "workflow").await;
                assert_eq!(leased["run_id"], run["run_id"], "{id}: {leased}");
            }
            other => panic!("{id}: {other}"),
        }
        ran += 1;
        runtime.close().await;
        database.remove().await;
    }
    assert_eq!(ran, 5, "every claim vector ran");
}

/// The contract's held-poll vector: a poll held under one descriptor is
/// stale once the worker re-registers another, and the replacement's own
/// poll is the claim authority for the explicit run.
#[tokio::test]
async fn contract_held_poll_vector_leaves_the_explicit_run_to_the_replacement() {
    let vector = fixtures()["registration_claim_vectors"].as_array().unwrap().iter()
        .find(|vector| vector["id"] == "descriptor-change-invalidates-held-poll").unwrap().clone();
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = register_declared(&app, "fenced", &vector["held_poll_registration"]).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let run = start(&app, "held-explicit").await;
    let task = poll(&app, "fenced", "workflow").await;
    let admitted = finish_task(&app, &task, group(&[Some("propagate"), Some("propagate")])).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    // Another worker runs the activities, so re-registering the fenced
    // worker leaves their leases alone.
    register_policies(&app, "activity-worker", None).await;
    let (first, second) = (poll(&app, "activity-worker", "activity").await, poll(&app, "activity-worker", "activity").await);
    assert_eq!(complete_activity(&app, &first).await.0, StatusCode::OK);
    still_waiting(&app, &poll(&app, "fenced", "workflow").await).await;
    // Registration times are whole seconds; let the replacement differ.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let held = {
        let app = app.clone();
        tokio::spawn(async move {
            request(&app, "POST", "/api/worker/workflow-tasks/poll",
                json!({"worker_id": "fenced", "task_queue": "test", "timeout_seconds": 4})).await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let (status, body) = register_declared(&app, "fenced", &vector["replacement_registration"]).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(complete_activity(&app, &second).await.0, StatusCode::OK);
    let (status, answer) = held.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["poll_status"], vector["expected"]["held_poll_claim"].as_str().unwrap(), "{answer}");
    assert!(answer["task"].is_null(), "{answer}");
    let replacement = poll(&app, "fenced", "workflow").await;
    assert_eq!(vector["expected"]["replacement_claim"], "eligible");
    assert_eq!(replacement["run_id"], run["run_id"], "{replacement}");
    runtime.close().await;
    database.remove().await;
}

/// A legacy worker on the same queue never takes an explicit run's next
/// task, even while it holds the only fresh registration; it keeps taking
/// legacy runs.
#[tokio::test]
async fn a_legacy_worker_keeps_legacy_runs_but_not_explicit_ones() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let explicit = retained_run(&database, &app, "explicit-run", &["propagate"]).await;
    register_policies(&app, "legacy", None).await;
    let legacy_run = start(&app, "legacy-run").await;
    let claimed = poll(&app, "legacy", "workflow").await;
    assert_eq!(claimed["run_id"], legacy_run["run_id"], "{claimed}");
    assert!(poll(&app, "legacy", "workflow").await.is_null(), "the explicit run's task is left waiting");
    assert_eq!(policy_findings(&app, "explicit-run").await.len(), 1);
    assert!(policy_findings(&app, "legacy-run").await.is_empty());
    register_policies(&app, "upgraded", Some(&["propagate"])).await;
    assert_eq!(poll(&app, "upgraded", "workflow").await["run_id"], explicit["run_id"]);
    runtime.close().await;
    database.remove().await;
}

/// A poll looks for policies in the history only if the run's summary leaves
/// room for one: it shows a group, or it doesn't cover the whole history.
#[tokio::test]
async fn a_current_summary_without_a_group_spares_the_poll_the_history() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let run = retained_run(&database, &app, "summarized", &["propagate"]).await;
    register_policies(&app, "legacy", None).await;
    assert!(poll(&app, "legacy", "workflow").await.is_null(), "the summary shows the group");
    database.execute("UPDATE workflow_run_summaries SET history_fan_out=0,history_event_count=history_event_count-1").await;
    assert!(poll(&app, "legacy", "workflow").await.is_null(), "an old summary decides nothing");
    // Only a summary that is wrong can show that the history isn't read.
    database.execute("UPDATE workflow_run_summaries SET history_event_count=history_event_count+1").await;
    assert_eq!(poll(&app, "legacy", "workflow").await["run_id"], run["run_id"]);
    runtime.close().await;
    database.remove().await;
}

async fn fail_retryable(app: &Router, task: &Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/worker/activity-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "activity_attempt_id": task["activity_attempt_id"],
            "failure": {"type": "RuntimeException", "message": "try again", "non_retryable": false}})).await
}

fn outcomes(history: &Value) -> Vec<(String, i64)> {
    history.as_array().unwrap().iter()
        .filter(|event| matches!(event["event_type"].as_str(), Some("ActivityCompleted" | "ActivityFailed")))
        .map(|event| (event["event_type"].as_str().unwrap().to_owned(), event["payload"]["parallel_group_index"].as_i64().unwrap()))
        .collect()
}

// .github#232 `settle`: the replayed history holds every member's result or
// failure. A cold reopen in between changes nothing, and the recorded policy
// routes the run away from a worker without `settle`.
#[tokio::test]
async fn a_settle_group_keeps_every_outcome_across_a_cold_reopen() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    let descriptor = &info["worker_protocol"]["server_capabilities"][FLAG];
    assert_eq!(descriptor, &json!({"supported": true, "version": 1, "policies": ["propagate", "cancel_remaining", "settle"]}));
    let declared = json!({"capabilities": [FLAG], "capability_manifest": {(FLAG): descriptor}});
    let (status, body) = register_declared(&app, "settle-worker", &declared).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let run = start(&app, "settle-activities").await;
    let initial = poll(&app, "settle-worker", "workflow").await;
    let admitted = finish_task(&app, &initial, group(&[Some("settle"), Some("settle"), Some("settle")])).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    let members: Vec<Value> = [(); 3].iter().map(|_| Value::Null).collect();
    let mut members = members;
    for member in members.iter_mut() {
        *member = poll(&app, "settle-worker", "activity").await;
    }
    let failed = fail_activity(&app, &members[1]).await;
    assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
    let woken = poll(&app, "settle-worker", "workflow").await;
    assert_eq!(woken["task_id"], failed.1["next_task_id"], "{}", failed.1);
    still_waiting(&app, &woken).await;
    let completed = complete_activity(&app, &members[0]).await;
    assert!(completed.1["next_task_id"].is_string(), "{}", completed.1);
    drop(app);
    first.close().await;

    let second = database.open().await.unwrap();
    let app = router(second.clone());
    let last = fail_activity(&app, &members[2]).await;
    assert_eq!(last.0, StatusCode::OK, "{}", last.1);
    assert_eq!(last.1["next_task_id"], completed.1["next_task_id"], "one ready task brings both outcomes: {}", last.1);
    // A propagate-only worker cannot take the settle run's task.
    register_policies(&app, "propagate-worker", Some(&["propagate"])).await;
    assert!(poll(&app, "propagate-worker", "workflow").await.is_null());
    let resumed = poll(&app, "settle-worker", "workflow").await;
    assert_eq!(resumed["task_id"], last.1["next_task_id"]);
    assert_eq!(outcomes(&resumed["history_events"]),
        [("ActivityFailed".to_owned(), 1), ("ActivityCompleted".to_owned(), 0), ("ActivityFailed".to_owned(), 2)]);
    assert_policy_on_every_group_event(&resumed["history_events"], "settle");
    let finished = finish_task(&app, &resumed, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_policy_on_every_group_event(&history, "settle");
    assert!(poll(&app, "settle-worker", "workflow").await.is_null(), "one wake");
    second.close().await;
    database.remove().await;
}

async fn cooperative_group_poll(app: &Router, worker: &str, queue: &str, kind: &str) -> Value {
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id":worker, "task_queue":queue, "timeout_seconds":0}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

async fn cooperative_group_finish(app: &Router, task: &Value, commands: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"], "workflow_task_attempt":task["workflow_task_attempt"],
            "commands":commands}), "1.20").await
}

// .github#232: the initiating failure settles every cancellable sibling in
// authored order, in one transition with the wake-up of the parent. Replay keeps this boundary after a
// restart, even when an abandoned sibling reports another outcome.
#[tokio::test]
async fn cancel_remaining_records_open_siblings_with_the_failure() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    let policy = "cancel_remaining";
    let worker = "cancel-siblings";
    let declared = json!({"capabilities":[FLAG,"cooperative_cancellation"],
        "capability_manifest":{(FLAG):{"supported":true,"version":1,"policies":[policy]}}});
    let registered = register_declared(&app, worker, &declared).await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);

    let run = start(&app, "cancel-group-open-siblings").await;
    let initial = cooperative_group_poll(&app, worker, "test", "workflow").await;
    let activity = || json!({"type": "schedule_activity", "activity_type": "echo_activity",
        "arguments": envelope(Payload::Array(vec![])), "start_to_close_timeout": 600});
    let mut retry = activity();
    retry["retry_policy"] = json!({"max_attempts": 2, "backoff_seconds": [600]});
    let mut abandon = activity();
    abandon["cancellation_policy"] = json!("abandon");
    abandon["schedule_to_close_timeout"] = json!(600);
    let commands = json!([
        mixed(0, 7, policy, activity()),
        mixed(1, 7, policy, json!({"type": "start_timer", "delay_seconds": 600})),
        mixed(2, 7, policy, activity()),
        mixed(3, 7, policy, json!({"type": "open_condition_wait", "condition_key": "approval", "timeout_seconds": 600})),
        mixed(4, 7, policy, retry),
        mixed(5, 7, policy, activity()),
        mixed(6, 7, policy, abandon),
    ]);
    let admitted = cooperative_group_finish(&app, &initial, commands).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);

    let scheduled = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let activities: Vec<_> = scheduled.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "ActivityScheduled").collect();
    let mut leases = Vec::with_capacity(activities.len());
    for expected in activities {
        let lease = cooperative_group_poll(&app, worker, "test", "activity").await;
        assert_eq!(lease["activity_execution_id"], expected["payload"]["activity_execution_id"], "{lease}");
        leases.push(lease);
    }
    let [finished, initiator, retrying, running, abandoned] = leases.as_slice() else {
        panic!("expected five ordered activity leases");
    };
    let completed = complete_activity(&app, finished).await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    still_waiting(&app, &cooperative_group_poll(&app, worker, "test", "workflow").await).await;
    let retry = fail_retryable(&app, retrying).await;
    assert_eq!(retry.0, StatusCode::OK, "{}", retry.1);
    let retry_task = retry.1["next_task_id"].as_str().expect("a retry task was scheduled");
    assert_ne!(retrying["task_id"], retry_task);
    assert!(cooperative_group_poll(&app, worker, "test", "workflow").await.is_null(), "there is no terminal failure yet");

    let failed = fail_activity(&app, initiator).await;
    assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
    let wake = failed.1["next_task_id"].as_str().expect("the initiating failure wakes the parent");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let events = history.as_array().unwrap();
    let boundary = events.iter().position(|event| event["event_type"] == "ActivityFailed").unwrap();
    assert_eq!(events[boundary]["payload"]["parallel_group_index"], 2);
    let failure_sequence = events[boundary]["sequence"].clone();
    let cancellations: Vec<_> = events[boundary + 1..].iter().map(|event| {
        assert_recorded_policy(event, policy);
        let payload = &event["payload"];
        assert_eq!(payload["parallel_group_cancellation"], json!({
            "schema": "durable-workflow.parallel-group-cancellation/v1",
            "policy": policy,
            "failure_event_sequence": failure_sequence,
            "failed_member_index": 2,
        }), "{event}");
        (event["event_type"].as_str().unwrap(), payload["parallel_group_index"].as_i64().unwrap())
    }).collect();
    assert_eq!(cancellations, [("TimerCancelled", 1), ("ConditionWaitCancelled", 3),
        ("TimerCancelled", 3), ("ActivityCancelled", 4), ("ActivityCancelled", 5)]);
    assert_eq!(timer_kind(&events[boundary + 3]), "condition_timeout");
    assert_eq!(events[boundary + 4]["payload"]["task"]["id"], retry_task);
    assert_eq!(events[boundary + 4]["payload"]["activity_attempt"]["status"], "failed");
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_run_waits WHERE kind='condition' AND status='cancelled' AND source_status='cancelled' AND task_status='cancelled' AND task_backed=FALSE").await, 1);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='timer' AND status='cancelled'").await, 2);
    let (status, stopped) = request_protocol(&app, "POST",
        &format!("/api/worker/activity-tasks/{}/heartbeat", running["task_id"].as_str().unwrap()),
        json!({"lease_owner":running["lease_owner"], "activity_attempt_id":running["activity_attempt_id"]}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    assert_eq!(stopped["cancel_requested"], true, "{stopped}");
    assert_eq!(stopped["can_continue"], false, "{stopped}");
    assert_eq!(stopped["heartbeat_recorded"], false, "{stopped}");
    let stale = complete_activity(&app, running).await;
    assert_eq!(stale.1["recorded"], false, "a cancelled lease cannot record another outcome: {}", stale.1);
    assert!(cooperative_group_poll(&app, worker, "test", "activity").await.is_null(), "the pending retry was cancelled");
    drop(app);
    first.close().await;

    let second = database.open().await.unwrap();
    let app = router(second.clone());
    let resumed = cooperative_group_poll(&app, worker, "test", "workflow").await;
    assert_eq!(resumed["task_id"], wake, "{resumed}");
    let replay = resumed["history_events"].as_array().unwrap();
    assert!(replay.len() >= events.len());
    for (consumed, recorded) in replay[boundary..events.len()].iter().zip(&events[boundary..]) {
        assert_eq!(consumed["sequence"], recorded["sequence"]);
        assert_eq!(consumed["event_type"], recorded["event_type"]);
        assert_eq!(consumed["payload"], recorded["payload"], "replay preserves every recorded failure and cancellation");
    }
    let late = complete_activity(&app, abandoned).await;
    assert_eq!(late.0, StatusCode::OK);
    assert!(late.1["next_task_id"].is_string(), "the workflow may wait for this member by itself: {}", late.1);
    let finished = cooperative_group_finish(&app, &resumed, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    assert!(cooperative_group_poll(&app, worker, "test", "workflow").await.is_null(), "the run has ended");
    second.close().await;
    database.remove().await;
}

fn child_member(index: i64, size: i64, policy: &str, mut command: Value) -> Value {
    let frame = json!({"parallel_group_id": format!("parallel-children:1:{size}"), "parallel_group_kind": "child",
        "parallel_group_base_sequence": 1, "parallel_group_size": size, "parallel_group_index": index,
        "parallel_group_policy": policy});
    for (field, value) in frame.as_object().unwrap() {
        command[field] = value.clone();
    }
    command["parallel_group_path"] = json!([frame]);
    command
}

// A grouped cancellation asks an active child cooperatively, records a root
// conflict without replacing the child's request, and leaves abandon alone.
#[tokio::test]
async fn cancel_remaining_records_child_request_outcomes_and_suppresses_late_wakes() {
    let policy = "cancel_remaining";
    let worker = "cancel-children";
    let child_worker = "group-child";
    for existing_root in [false, true] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let declared = json!({"capabilities":[FLAG,"cooperative_cancellation"],
            "capability_manifest":{(FLAG):{"supported":true,"version":1,"policies":[policy]}}});
        let registered = register_declared(&app, worker, &declared).await;
        assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
        let child_registration = request_protocol(&app, "POST", "/api/worker/register",
            json!({"worker_id":child_worker, "task_queue":"children", "runtime":"php",
                "supported_workflow_types":["child"], "supported_activity_types":[],
                "capabilities":["cooperative_cancellation"]}), "1.20").await;
        assert_eq!(child_registration.0, StatusCode::CREATED, "{}", child_registration.1);

        let parent = start(&app, "cancel-group-child").await;
        let initial = cooperative_group_poll(&app, worker, "test", "workflow").await;
        let commands = json!(["try_cancel", "abandon", "abandon"].iter().enumerate().map(|(index, mode)| {
            let mut command = child_command(index as i64);
            command["queue"] = json!("children");
            command["cancellation_policy"] = json!(mode);
            child_member(index as i64, 3, policy, command)
        }).collect::<Vec<_>>());
        let admitted = cooperative_group_finish(&app, &initial, commands).await;
        assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
        let child_poll = || cooperative_group_poll(&app, child_worker, "children", "workflow");
        let requested = child_poll().await;
        let abandoned = child_poll().await;
        let initiator = child_poll().await;
        let before = run_history(&app, &parent["workflow_id"], &parent["run_id"]).await;
        let started: Vec<_> = before.as_array().unwrap().iter()
            .filter(|event| event["event_type"] == "ChildRunStarted").collect();
        assert_eq!(started.len(), 3);
        assert_eq!(started[0]["payload"]["child_workflow_run_id"], requested["run_id"]);
        assert_eq!(started[1]["payload"]["child_workflow_run_id"], abandoned["run_id"]);
        assert_eq!(started[2]["payload"]["child_workflow_run_id"], initiator["run_id"]);
        if existing_root {
            let response = request(&app, "POST", &format!("/api/workflows/{}/runs/{}/cancel",
                requested["workflow_id"].as_str().unwrap(), requested["run_id"].as_str().unwrap()),
                json!({"reason":"independent request","cleanup_timeout_seconds":300})).await;
            assert_eq!(response.0, StatusCode::ACCEPTED, "{}", response.1);
        }
        let child_prefix = run_history(&app, &requested["workflow_id"], &requested["run_id"]).await;
        let failed = cooperative_group_finish(&app, &initiator, json!([{"type":"fail_workflow", "message":"child failed"}])).await;
        assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);

        let parent_history = run_history(&app, &parent["workflow_id"], &parent["run_id"]).await;
        let events = parent_history.as_array().unwrap();
        let boundary = events.iter().position(|event| event["event_type"] == "ChildRunFailed").unwrap();
        assert_eq!(events.len(), boundary + 2, "{parent_history}");
        let child_request = &events[boundary + 1];
        assert_eq!(child_request["event_type"], "ChildCancellationRequested");
        assert_recorded_policy(child_request, policy);
        let payload = &child_request["payload"];
        assert_eq!(payload["parallel_group_index"], 0);
        assert_eq!(payload["child_workflow_run_id"], requested["run_id"]);
        assert_eq!(payload["parallel_group_cancellation"]["failure_event_sequence"], events[boundary]["sequence"]);
        assert_eq!(payload["parallel_group_cancellation"]["failed_member_index"], 2);
        assert_eq!(payload["request_outcome"], if existing_root { "rejected" } else { "accepted" });
        assert_eq!(payload["rejection_reason"], if existing_root { json!("cancellation_root_conflict") } else { Value::Null });

        let child_history = run_history(&app, &requested["workflow_id"], &requested["run_id"]).await;
        let child_events = child_history.as_array().unwrap();
        if existing_root {
            assert_eq!(child_history, child_prefix, "a rejected child request writes no history");
        } else {
            assert_eq!(child_events.last().unwrap()["event_type"], "CooperativeCancellationRequested");
            assert_eq!(child_events.len(), child_prefix.as_array().unwrap().len() + 1);
        }
        if !existing_root {
            let (status, debug) = request(&app, "GET", &format!("/api/workflows/{}/runs/{}/debug",
                requested["workflow_id"].as_str().unwrap(), requested["run_id"].as_str().unwrap()), Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{debug}");
            let view = &debug["cancellation_cascade"];
            assert_eq!(view["root"]["source"], "parallel_group", "{view}");
            assert_eq!(view["root"]["root_workflow_run_id"], parent["run_id"], "{view}");
            assert_eq!(view["inspection_complete"], true, "{view}");
        }
        let abandoned_history = run_history(&app, &abandoned["workflow_id"], &abandoned["run_id"]).await;
        assert!(!has(&abandoned_history, "CooperativeCancellationRequested", None));

        let resumed = cooperative_group_poll(&app, worker, "test", "workflow").await;
        assert!(resumed["task_id"].is_string(), "{resumed}");
        let late = cooperative_group_finish(&app, &abandoned, json!([{"type":"complete_workflow",
            "result":envelope(Payload::Null)}])).await;
        assert_eq!(late.0, StatusCode::OK, "{}", late.1);
        assert!(cooperative_group_poll(&app, worker, "test", "workflow").await.is_null(), "late child completion adds no wake");
        runtime.close().await;
        database.remove().await;
    }
}

// Force a storage error after the initiating failure and sibling updates.
// The same lease can report its failure again after storage recovers.
#[tokio::test]
async fn cancel_remaining_rolls_back_failure_and_siblings_when_a_cancellation_cannot_record() {
    let database = TestDatabase::Sqlite(tempfile::tempdir().unwrap());
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let worker = "atomic-cancellation";
    register_policies(&app, worker, Some(&["cancel_remaining"])).await;
    let run = start(&app, "cancel-group-rollback").await;
    let workflow = poll(&app, worker, "workflow").await;
    let admitted = finish_task(&app, &workflow, group(&[Some("cancel_remaining"), Some("cancel_remaining")])).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    let sibling = poll(&app, worker, "activity").await;
    let failing = poll(&app, worker, "activity").await;
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;

    database.execute("CREATE TRIGGER reject_sibling_cancellation BEFORE INSERT ON workflow_history_events WHEN NEW.event_type='ActivityCancelled' BEGIN SELECT RAISE(ABORT, 'sibling cancellation rejected'); END").await;
    let failed = fail_activity(&app, &failing).await;
    assert!(failed.0.is_server_error(), "{}", failed.1);
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, before);
    assert!(poll(&app, worker, "workflow").await.is_null());
    let receipt = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/heartbeat", sibling["task_id"].as_str().unwrap()),
        json!({"lease_owner": sibling["lease_owner"], "activity_attempt_id": sibling["activity_attempt_id"]})).await;
    assert_eq!(receipt.0, StatusCode::OK, "{}", receipt.1);
    assert_eq!(receipt.1["can_continue"], true, "{}", receipt.1);

    database.execute("DROP TRIGGER reject_sibling_cancellation").await;
    let committed = fail_activity(&app, &failing).await;
    assert_eq!(committed.0, StatusCode::OK, "{}", committed.1);
    let event_stream = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let outcomes: Vec<_> = event_stream.as_array().unwrap().iter()
        .filter_map(|event| event["event_type"].as_str())
        .filter(|kind| matches!(*kind, "ActivityFailed" | "ActivityCancelled"))
        .collect();
    assert_eq!(outcomes, ["ActivityFailed", "ActivityCancelled"]);
    assert_eq!(poll(&app, worker, "workflow").await["task_id"], committed.1["next_task_id"]);
    assert!(poll(&app, worker, "workflow").await.is_null(), "exactly one wake");
    runtime.close().await;
    database.remove().await;
}


// A retried member has no outcome yet, so it doesn't wake the workflow.
#[tokio::test]
async fn a_retry_in_a_settle_group_is_no_outcome() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_policies(&app, "settle-worker", Some(&["settle"])).await;
    start(&app, "settle-retry").await;
    let initial = poll(&app, "settle-worker", "workflow").await;
    let mut commands = group(&[Some("settle"), Some("settle")]);
    commands[0]["retry_policy"] = json!({"max_attempts": 2, "backoff_seconds": [0]});
    let admitted = finish_task(&app, &initial, commands).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    let (retried, sibling) = (poll(&app, "settle-worker", "activity").await, poll(&app, "settle-worker", "activity").await);
    let failed = fail_retryable(&app, &retried).await;
    assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
    assert!(poll(&app, "settle-worker", "workflow").await.is_null(), "a retry isn't an outcome");
    assert!(complete_activity(&app, &sibling).await.1["next_task_id"].is_string());
    still_waiting(&app, &poll(&app, "settle-worker", "workflow").await).await;
    let (status, attempt) = request(&app, "POST", "/api/worker/activity-tasks/poll",
        json!({"worker_id": "settle-worker", "task_queue": "test", "timeout_seconds": 5})).await;
    assert_eq!(status, StatusCode::OK, "{attempt}");
    let attempt = attempt["task"].clone();
    assert_eq!(attempt["attempt_number"], 2, "{attempt}");
    let last = fail_activity(&app, &attempt).await;
    assert!(last.1["next_task_id"].is_string(), "the final attempt's failure is the last outcome: {}", last.1);
    runtime.close().await;
    database.remove().await;
}

// Children, and an activity beside a timer.
#[tokio::test]
async fn each_outcome_of_a_settle_group_wakes_the_workflow() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_policies(&app, "settle-worker", Some(&["settle"])).await;
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id": "child-worker",
        "task_queue": "children", "runtime": "php", "supported_workflow_types": ["child"], "supported_activity_types": []})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let run = start(&app, "settle-children").await;
    let task = poll(&app, "settle-worker", "workflow").await;
    let commands = json!((0..2).map(|index| {
        let frame = json!({"parallel_group_id": "parallel-children:1:2", "parallel_group_kind": "child",
            "parallel_group_base_sequence": 1, "parallel_group_size": 2, "parallel_group_index": index,
            "parallel_group_policy": "settle"});
        let mut command = child_command(index);
        command["queue"] = json!("children");
        for (field, value) in frame.as_object().unwrap() {
            command[field] = value.clone();
        }
        command["parallel_group_path"] = json!([frame]);
        command
    }).collect::<Vec<_>>());
    assert_eq!(finish_task(&app, &task, commands).await.0, StatusCode::OK);
    let child_poll = || async {
        let (status, body) = request(&app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id": "child-worker", "task_queue": "children", "timeout_seconds": 0})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["task"].clone()
    };
    let (failing, completing) = (child_poll().await, child_poll().await);
    assert_eq!(finish_task(&app, &failing, json!([{"type": "fail_workflow", "message": "child failed"}])).await.0, StatusCode::OK);
    still_waiting(&app, &poll(&app, "settle-worker", "workflow").await).await;
    assert_eq!(finish_task(&app, &completing, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await.0,
        StatusCode::OK);
    let resumed = poll(&app, "settle-worker", "workflow").await;
    assert!(resumed["task_id"].is_string(), "{resumed}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let checked = assert_policy_on_every_group_event(&history, "settle");
    assert!(checked.contains(&"ChildRunFailed".to_owned()) && checked.contains(&"ChildRunCompleted".to_owned()), "{checked:?}");
    let finished = finish_task(&app, &resumed, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);

    let timer_run = start(&app, "settle-timer").await;
    let task = poll(&app, "settle-worker", "workflow").await;
    let frame = |index: i64| json!({"parallel_group_id": "parallel-calls:1:2", "parallel_group_kind": "mixed",
        "parallel_group_base_sequence": 1, "parallel_group_size": 2, "parallel_group_index": index, "parallel_group_policy": "settle"});
    let member = |index: i64, mut command: Value| {
        for (field, value) in frame(index).as_object().unwrap() {
            command[field] = value.clone();
        }
        command["parallel_group_path"] = json!([frame(index)]);
        command
    };
    let commands = json!([member(0, json!({"type": "schedule_activity", "activity_type": "echo_activity",
        "arguments": envelope(Payload::Array(vec![]))})), member(1, json!({"type": "start_timer", "delay_seconds": 1}))]);
    assert_eq!(finish_task(&app, &task, commands).await.0, StatusCode::OK);
    let activity = poll(&app, "settle-worker", "activity").await;
    assert!(fail_activity(&app, &activity).await.1["next_task_id"].is_string());
    still_waiting(&app, &poll(&app, "settle-worker", "workflow").await).await;
    let history = wait_for_history(&app, &timer_run, |history| has(history, "TimerFired", None)).await;
    assert_policy_on_every_group_event(&history, "settle");
    let resumed = poll(&app, "settle-worker", "workflow").await;
    assert!(resumed["task_id"].is_string(), "{resumed}");
    runtime.close().await;
    database.remove().await;
}

/// When the scope's cancellation is requested, and by whom.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ScopeRequest {
    /// The run is cancelled after the group has failed.
    Run,
    /// Workflow code cancels the scope after the group has failed.
    Workflow,
    /// The run is cancelled while the group is open, then the group fails.
    RunFirst,
    /// As `RunFirst`, and the group fails between `prepare` and `deliver`.
    RunPrepared,
}

/// A scope whose `cancel_remaining` group fails, and which is then cancelled:
/// the member the policy cancelled keeps that outcome, and the delivery goes
/// through (Server #2077).
#[tokio::test]
async fn a_scope_is_cancelled_after_its_group_cancelled_a_member() {
    for member in ["timer", "activity", "condition", "child"] {
        for request in [ScopeRequest::Run, ScopeRequest::Workflow, ScopeRequest::RunFirst, ScopeRequest::RunPrepared] {
            cancel_scope_after_group(member, request).await;
        }
    }
}

async fn cancel_scope_after_group(member: &str, how: ScopeRequest) {
    let case = format!("{member}, {how:?}");
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let worker = "scope-group";
    let declared = json!({"capabilities": [FLAG, "cooperative_cancellation"],
        "capability_manifest": {(FLAG): {"supported": true, "version": 1, "policies": ["cancel_remaining"]}}});
    let registered = register_declared(&app, worker, &declared).await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "scope-kid", "task_queue": "children",
        "runtime": "php", "supported_workflow_types": ["child"], "supported_activity_types": [],
        "capabilities": ["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let call = async |task: &Value, route: &str, extra: Value| {
        let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, "1.20").await
    };

    let run = start(&app, "scope-after-group").await;
    let first = cooperative_group_poll(&app, worker, "test", "workflow").await;
    let (status, opened) = call(&first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
    assert_eq!(status, StatusCode::OK, "{case}: {opened}");
    let scope = opened["scope_id"].clone();
    let activity = || json!({"type": "schedule_activity", "activity_type": "echo_activity", "arguments": envelope(Payload::Array(vec![]))});
    let other = match member {
        "timer" => json!({"type": "start_timer", "delay_seconds": 600}),
        "activity" => activity(),
        "condition" => json!({"type": "open_condition_wait", "condition_key": "approval", "timeout_seconds": 600}),
        _ => json!({"type": "start_child_workflow", "workflow_type": "child", "queue": "children",
            "cancellation_policy": "try_cancel", "arguments": envelope(Payload::Array(vec![]))}),
    };
    let commands: Vec<Value> = [activity(), other].into_iter().enumerate().map(|(index, mut command)| {
        let frame = json!({"parallel_group_id": "parallel-calls:2:2", "parallel_group_kind": "mixed", "parallel_group_base_sequence": 2,
            "parallel_group_size": 2, "parallel_group_index": index, "parallel_group_policy": "cancel_remaining"});
        command.as_object_mut().unwrap().extend(frame.as_object().unwrap().clone());
        command["parallel_group_path"] = json!([frame]);
        command["cancellation_scope_id"] = scope.clone();
        command
    }).collect();
    let (status, body) = call(&first, "complete", json!({"commands": commands})).await;
    assert_eq!(status, StatusCode::OK, "{case}: {body}");
    let failing = cooperative_group_poll(&app, worker, "test", "activity").await;
    let kid = if member == "child" { cooperative_group_poll(&app, "scope-kid", "children", "workflow").await } else { Value::Null };

    let cancel_run = async || {
        let (status, body) = request(&app, "POST", "/api/workflows/scope-after-group/cancel", json!({"cleanup_timeout_seconds": 300})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{case}: {body}");
    };
    let scope_request = async || {
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        history.as_array().unwrap().iter().find(|event| event["event_type"] == "CancellationScopeRequested")
            .map(|event| event["payload"]["request_id"].clone()).unwrap_or_else(|| panic!("{case}: {history}"))
    };
    let at_group = |request: &Value| json!({"scope_id": scope, "request_id": request, "sequence": 2, "call_kind": "parallel", "sequence_span": 2});
    let (resume, at) = match how {
        ScopeRequest::Run | ScopeRequest::Workflow => {
            let failed = fail_activity(&app, &failing).await;
            assert_eq!(failed.0, StatusCode::OK, "{case}: {}", failed.1);
            let caught = cooperative_group_poll(&app, worker, "test", "workflow").await;
            let mut next = vec![json!({"type": "start_timer", "delay_seconds": 600, "cancellation_scope_id": scope})];
            if how == ScopeRequest::Workflow {
                next.push(json!({"type": "request_scope_cancellation", "scope_id": scope, "reason": "stop", "cleanup_timeout_seconds": 300}));
            }
            let (status, body) = call(&caught, "complete", json!({"commands": next})).await;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            if how == ScopeRequest::Run {
                cancel_run().await;
            }
            let request = scope_request().await;
            let resume = cooperative_group_poll(&app, worker, "test", "workflow").await;
            (resume, json!({"scope_id": scope, "request_id": request, "sequence": 4, "call_kind": "timer"}))
        }
        ScopeRequest::RunFirst | ScopeRequest::RunPrepared => {
            cancel_run().await;
            if how == ScopeRequest::RunFirst {
                let failed = fail_activity(&app, &failing).await;
                assert_eq!(failed.0, StatusCode::OK, "{case}: {}", failed.1);
            }
            (cooperative_group_poll(&app, worker, "test", "workflow").await, at_group(&scope_request().await))
        }
    };
    let (status, prepared) = call(&resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{case}: {prepared}");
    if how == ScopeRequest::RunPrepared {
        let failed = fail_activity(&app, &failing).await;
        assert_eq!(failed.0, StatusCode::OK, "{case}: {}", failed.1);
    }
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let (status, delivered) = call(&resume, "cancellation-scopes/deliver", at.clone()).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{case}: {delivered}");

    // The policy's cancellation stays the member's one outcome, and the
    // delivery doesn't claim it.
    let kind = match member { "timer" => "TimerCancelled", "activity" => "ActivityCancelled", "condition" => "ConditionWaitCancelled", _ => "" };
    let own = |history: &Value| history.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == kind && event["payload"]["sequence"] == 3).cloned().collect::<Vec<_>>();
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    if member != "child" {
        assert_eq!(own(&history).len(), 1, "{case}: {history}");
        assert_eq!(own(&history), own(&before), "{case}");
        assert_eq!(own(&history)[0]["payload"]["parallel_group_cancellation"]["policy"], "cancel_remaining", "{case}");
        assert!(own(&history)[0]["payload"].get("cancellation_scope").is_none(), "{case}");
    }
    let receipts = |answer: &Value, field: &str| answer[field].as_array().unwrap().iter()
        .find(|receipt| receipt["sequence"] == 3).cloned().unwrap_or(Value::Null);
    match member {
        "timer" => assert_eq!((&receipts(&delivered, "timer_cancellations")["fenced"], &receipts(&delivered, "timer_cancellations")["history_event_id"]),
            (&json!(false), &Value::Null), "{case}: {delivered}"),
        "activity" => assert_eq!(receipts(&delivered, "activity_cancellations")["fenced"], false, "{case}: {delivered}"),
        "condition" => assert_eq!(receipts(&delivered, "wait_cancellations")["cancelled"], false, "{case}: {delivered}"),
        _ => {
            // The child has one request, the group's, and keeps it.
            let kid_history = run_history(&app, &kid["workflow_id"], &kid["run_id"]).await;
            let requests: Vec<_> = kid_history.as_array().unwrap().iter()
                .filter(|event| event["event_type"] == "CooperativeCancellationRequested").collect();
            assert_eq!(requests.len(), 1, "{case}: {kid_history}");
            assert_eq!(requests[0]["payload"]["cancellation"]["source"], "parallel_group", "{case}");
            assert_eq!(delivered["child_cancellations"][0]["request_id"], requests[0]["payload"]["cancellation"]["request_id"], "{case}: {delivered}");
            assert_eq!(delivered["child_cancellations"][0]["ready"], true, "{case}: {delivered}");
        }
    }
    // A repeated delivery answers the same and writes nothing.
    let (status, again) = call(&resume, "cancellation-scopes/deliver", at).await;
    assert_eq!(status, StatusCode::OK, "{case}: {again}");
    for field in ["history_event_id", "activity_cancellations", "timer_cancellations", "wait_cancellations", "child_cancellations"] {
        assert_eq!(again[field], delivered[field], "{case}: {field}");
    }
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, history, "{case}");

    // The cleanup runs.
    let (status, body) = call(&resume, "complete", json!({"commands": [{"type": "complete_workflow", "result": envelope(Payload::Long(1))}]})).await;
    assert_eq!(status, StatusCode::OK, "{case}: {body}");
    runtime.close().await;
    database.remove().await;
}

/// The cancellation of a run or a scope ends the group that the workflow waits
/// for. A child of the group ends later, and the members that the cancellation
/// has ended don't stand in its way.
#[tokio::test]
async fn a_child_ends_after_the_cancellation_has_ended_its_group() {
    for scoped in [false, true] {
        for members in [&["child", "condition"][..], &["child", "timer"], &["child", "activity"], &["child", "child"],
            // Two runs in which PHP's random programs found the fault (Server #2386).
            &["child", "timer", "timed condition"], &["child", "timer", "timed condition", "nested child", "nested timer"]]
        {
            end_child_after_cancellation(members, scoped).await;
        }
    }
}

async fn end_child_after_cancellation(members: &[&str], scoped: bool) {
    let case = format!("{members:?}, scoped: {scoped}");
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let declared = json!({"capabilities": [FLAG, "cooperative_cancellation"],
        "capability_manifest": {(FLAG): {"supported": true, "version": 1, "policies": ["cancel_remaining"]}}});
    let registered = register_declared(&app, "parent", &declared).await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "kid", "task_queue": "children",
        "runtime": "php", "supported_workflow_types": ["child"], "supported_activity_types": [],
        "capabilities": ["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let call = async |task: &Value, route: &str, extra: Value| {
        let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, "1.20").await;
        assert_eq!(status, StatusCode::OK, "{case}, {route}: {body}");
        body
    };

    let run = start(&app, "cancelled-group").await;
    let first = cooperative_group_poll(&app, "parent", "test", "workflow").await;
    let (scope, base) = if scoped {
        (call(&first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await["scope_id"].clone(), 2)
    } else {
        (Value::Null, 1)
    };
    let children = members.iter().filter(|member| member.ends_with("child")).count();
    let kind = if children == members.len() { "child" } else { "mixed" };
    let frame = |base: usize, size: usize, index: usize| json!({
        "parallel_group_id": format!("parallel-{}:{base}:{size}", if kind == "child" { "children" } else { "calls" }),
        "parallel_group_kind": kind, "parallel_group_base_sequence": base, "parallel_group_size": size,
        "parallel_group_index": index, "parallel_group_policy": "cancel_remaining"});
    let outer = members.iter().filter(|member| !member.starts_with("nested")).count();
    let commands: Vec<Value> = members.iter().enumerate().map(|(index, member)| {
        let mut command = match member.trim_start_matches("nested ") {
            "timer" => json!({"type": "start_timer", "delay_seconds": 600}),
            "activity" => json!({"type": "schedule_activity", "activity_type": "echo_activity", "arguments": envelope(Payload::Array(vec![]))}),
            "condition" => json!({"type": "open_condition_wait", "condition_key": "approval"}),
            "timed condition" => json!({"type": "open_condition_wait", "condition_key": "approval", "timeout_seconds": 600}),
            _ => json!({"type": "start_child_workflow", "workflow_type": "child", "queue": "children",
                "cancellation_policy": "try_cancel", "arguments": envelope(Payload::Array(vec![]))}),
        };
        let mut path = vec![frame(base, members.len(), index)];
        if index >= outer {
            path.push(frame(base + outer, members.len() - outer, index - outer));
        }
        command.as_object_mut().unwrap().extend(path.last().unwrap().as_object().unwrap().clone());
        command["parallel_group_path"] = json!(path);
        if scoped {
            command["cancellation_scope_id"] = scope.clone();
        }
        command
    }).collect();
    call(&first, "complete", json!({"commands": commands})).await;

    let (status, requested) = request(&app, "POST", "/api/workflows/cancelled-group/cancel", json!({"cleanup_timeout_seconds": 300})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{case}: {requested}");
    let resume = cooperative_group_poll(&app, "parent", "test", "workflow").await;
    let mut at = json!({"request_id": requested["cancellation_request"]["request_id"], "sequence": base, "call_kind": "parallel", "sequence_span": members.len()});
    if scoped {
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let request = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CancellationScopeRequested").unwrap();
        at["request_id"] = request["payload"]["request_id"].clone();
        at["scope_id"] = scope.clone();
        call(&resume, "cancellation-scopes/prepare", at.clone()).await;
        call(&resume, "cancellation-scopes/deliver", at).await;
    } else {
        call(&resume, "deliver-cancellation", at).await;
    }
    // The cleanup goes on while the children end.
    call(&resume, "complete", json!({"commands": [{"type": "start_timer", "delay_seconds": 600}]})).await;
    for _ in 0..children {
        let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let kid = cooperative_group_poll(&app, "kid", "children", "workflow").await;
        call(&kid, "complete", json!({"commands": [{"type": "fail_workflow", "message": "cancelled"}]})).await;
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let (old, new) = history.as_array().unwrap().split_at(before.as_array().unwrap().len());
        assert_eq!(old, before.as_array().unwrap().as_slice(), "{case}");
        let new: Vec<_> = new.iter().map(|event| event["event_type"].as_str().unwrap()).collect();
        assert!(matches!(new[..], ["ChildRunCancelled" | "ChildRunFailed"]), "{case}: only the child's end is recorded: {new:?}");
    }
    assert!(!cooperative_group_poll(&app, "parent", "test", "workflow").await.is_null(), "{case}: the cleanup may wait for the child");
    runtime.close().await;
    database.remove().await;
}

/// A workflow can wait for one member by itself, while its group is open and
/// after a failure or a cancellation has ended the group for it. The end of this
/// member then has to wake it, whatever the other members do.
#[tokio::test]
async fn a_member_is_awaited_by_itself() {
    let mut asleep = Vec::new();
    for policy in [None, Some("propagate"), Some("cancel_remaining"), Some("settle")] {
        for awaited in ["activity", "child"] {
            for group in ["open", "failed", "cancelled"] {
                if !member_alone_wakes(policy, awaited, group).await {
                    asleep.push((policy, awaited, group));
                }
            }
        }
    }
    assert!(asleep.is_empty(), "the workflow sleeps on after the member's end: {asleep:?}");
}

/// The worker that has the run's task doesn't see an end that arrives in the
/// meantime, so this end has to lead to another task.
#[tokio::test]
async fn a_member_that_ends_during_a_task_leads_to_another_one() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "worker", json!(["echo"]), json!(["echo_activity"])).await;
    start(&app, "during-a-task").await;
    let initial = poll(&app, "worker", "workflow").await;
    assert_eq!(finish_task(&app, &initial, group(&[None, None, None])).await.0, StatusCode::OK);
    let mut members = Vec::new();
    for _ in 0..3 {
        members.push(poll(&app, "worker", "activity").await);
    }
    assert_eq!(complete_activity(&app, &members[0]).await.0, StatusCode::OK);
    let task = poll(&app, "worker", "workflow").await;
    assert_eq!(outcomes(&task["history_events"]).len(), 1, "{task}");
    assert_eq!(complete_activity(&app, &members[1]).await.0, StatusCode::OK);
    still_waiting(&app, &task).await;
    let next = poll(&app, "worker", "workflow").await;
    assert_ne!(next["task_id"], task["task_id"]);
    assert_eq!(outcomes(&next["history_events"]).len(), 2, "{next}");
    still_waiting(&app, &next).await;
    assert!(poll(&app, "worker", "workflow").await.is_null(), "nothing else has ended");
    runtime.close().await;
    database.remove().await;
}

async fn member_alone_wakes(policy: Option<&str>, awaited: &str, group: &str) -> bool {
    let case = format!("{policy:?}, {awaited}, {group}");
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let policies: Vec<_> = policy.into_iter().collect();
    let declared = json!({"capabilities": [FLAG, "cooperative_cancellation"],
        "capability_manifest": {(FLAG): {"supported": true, "version": 1, "policies": if policies.is_empty() { vec!["propagate"] } else { policies }}}});
    let registered = register_declared(&app, "parent", &declared).await;
    assert_eq!(registered.0, StatusCode::CREATED, "{case}: {}", registered.1);
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "kid", "task_queue": "children",
        "runtime": "php", "supported_workflow_types": ["child"], "supported_activity_types": [],
        "capabilities": ["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{case}: {body}");

    start(&app, "member-alone").await;
    let first = cooperative_group_poll(&app, "parent", "test", "workflow").await;
    let activity = |cancellation: &str| json!({"type": "schedule_activity", "activity_type": "echo_activity", "cancellation_policy": cancellation,
        "schedule_to_close_timeout": 600, "arguments": envelope(Payload::Array(vec![]))});
    let member = if awaited == "activity" { activity("abandon") } else {
        json!({"type": "start_child_workflow", "workflow_type": "child", "queue": "children", "cancellation_policy": "abandon",
            "arguments": envelope(Payload::Array(vec![]))})
    };
    let commands: Vec<Value> = [activity("try_cancel"), json!({"type": "start_timer", "delay_seconds": 600}), member].into_iter().enumerate()
        .map(|(index, command)| {
            let mut command = mixed(index as i64, 3, policy.unwrap_or_default(), command);
            if policy.is_none() {
                command.as_object_mut().unwrap().remove("parallel_group_policy");
                command["parallel_group_path"][0].as_object_mut().unwrap().remove("parallel_group_policy");
            }
            command
        }).collect();
    let admitted = cooperative_group_finish(&app, &first, json!(commands)).await;
    assert_eq!(admitted.0, StatusCode::OK, "{case}: {}", admitted.1);
    let failing = cooperative_group_poll(&app, "parent", "test", "activity").await;

    let task = if group == "cancelled" {
        let (status, requested) = request(&app, "POST", "/api/workflows/member-alone/cancel", json!({"cleanup_timeout_seconds": 300})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{case}: {requested}");
        let task = cooperative_group_poll(&app, "parent", "test", "workflow").await;
        let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap()),
            json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"],
                "request_id": requested["cancellation_request"]["request_id"], "sequence": 1, "call_kind": "parallel", "sequence_span": 3}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        Some(task)
    } else if group == "failed" {
        let failed = fail_activity(&app, &failing).await;
        assert_eq!(failed.0, StatusCode::OK, "{case}: {}", failed.1);
        Some(cooperative_group_poll(&app, "parent", "test", "workflow").await)
    } else {
        None
    };
    // The workflow catches what ended the group and waits for the member.
    if let Some(task) = task {
        let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
            json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"],
                "failure": {"type": "WorkflowTaskWaitingForHistory", "message": "Workflow task waiting for scheduled history."}}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
    }
    assert!(cooperative_group_poll(&app, "parent", "test", "workflow").await.is_null(), "{case}: nothing has ended yet");

    if awaited == "activity" {
        let member = cooperative_group_poll(&app, "parent", "test", "activity").await;
        let completed = complete_activity(&app, &member).await;
        assert_eq!(completed.0, StatusCode::OK, "{case}: {}", completed.1);
    } else {
        let kid = cooperative_group_poll(&app, "kid", "children", "workflow").await;
        let completed = cooperative_group_finish(&app, &kid, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
        assert_eq!(completed.0, StatusCode::OK, "{case}: {}", completed.1);
    }
    let woken = cooperative_group_poll(&app, "parent", "test", "workflow").await;
    let end = if awaited == "activity" { "ActivityCompleted" } else { "ChildRunCompleted" };
    if !woken.is_null() {
        assert_eq!(woken["history_events"].as_array().unwrap().last().unwrap()["event_type"], end, "{case}");
    }
    runtime.close().await;
    database.remove().await;
    !woken.is_null()
}
