use super::*;

// Server #1827: `…/local-activities/checkpoint-group` admits a group of
// prepared local activities together (`checkpointLocalActivityGroup`), and
// prepare starts each admitted member (`prepareAdmittedMember`).

const PREPARED: &str = "prepared_local_activities";
const GROUPS: &str = "prepared_local_activity_groups";

async fn register(app: &Router, worker: &str, capabilities: Value) {
    let registered = request_protocol(app, "POST", "/api/worker/register",
        json!({"worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":[],"capabilities":capabilities}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

async fn claim(app: &Router, worker: &str) -> Value {
    let response = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":worker,"task_queue":"test","timeout_seconds":2}), "1.20").await;
    assert_eq!(response.0, StatusCode::OK, "{}", response.1);
    response.1["task"].clone()
}

fn entry(base: i64, size: i64, index: i64) -> Value {
    json!({"parallel_group_id":format!("parallel-activities:{base}:{size}"),"parallel_group_kind":"activity",
        "parallel_group_base_sequence":base,"parallel_group_size":size,"parallel_group_index":index})
}

/// A prepared member: a local descriptor with its group at the top level
/// and as a one-group path.
fn member(kind: &str, base: i64, size: i64, index: i64) -> Value {
    let entry = entry(base, size, index);
    let mut command = json!({"type":kind,"activity_type":format!("greet-{index}"),"arguments":envelope(Payload::Long(index)),
        "start_to_close_timeout":60});
    command.as_object_mut().unwrap().extend(entry.as_object().unwrap().clone());
    command["parallel_group_path"] = json!([entry]);
    command
}

/// The member with its codec named beside its arguments: as PHP's worker
/// sends it (an envelope), or as encoded text.
fn encoded(mut command: Value, text: bool) -> Value {
    let envelope = command["arguments"].clone();
    if text {
        command["arguments"] = envelope["blob"].clone();
    }
    command["payload_codec"] = envelope["codec"].clone();
    command
}

async fn checkpoint_group(app: &Router, task: &Value, id: &str, start: i64, commands: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/local-activities/checkpoint-group",
        task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"checkpoint_id":id,
            "start_sequence":start,"commands":commands}), "1.20").await
}

async fn prepare(app: &Router, task: &Value, sequence: i64, worker_attempt: &str, descriptor: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/local-activities/prepare", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"sequence":sequence,
            "worker_attempt_id":worker_attempt,"descriptor":descriptor}), "1.20").await
}

async fn outcome(app: &Router, task: &Value, attempt: &Value, result: i64) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/local-activities/{}/outcome",
        task["task_id"].as_str().unwrap(), attempt.as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "report":{"outcome":"completed","result":envelope(Payload::Long(result))}}), "1.20").await
}

fn events<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

/// The checkpoint admits both members as pending local executions with the
/// group admission on their `ActivityScheduled`, and answers its receipt;
/// a retry answers the same receipt. Prepare then starts each member, and
/// the turn completes past the group.
#[tokio::test]
async fn a_group_admits_its_members_and_prepare_starts_each() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "group-worker", json!(["cooperative_cancellation", PREPARED, GROUPS])).await;
    let run = start(&app, "group-complete").await;
    let task = claim(&app, "group-worker").await;

    // The members name their codec as PHP's worker does, the second as text.
    let commands = json!([encoded(member("prepare_local_activity", 1, 2, 0), false), encoded(member("prepare_local_activity", 1, 2, 1), true)]);
    let (status, receipt) = checkpoint_group(&app, &task, "group-1", 1, commands.clone()).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!((receipt["checkpointed"].clone(), receipt["duplicate"].clone(), receipt["reason"].clone(),
        receipt["start_sequence"].clone(), receipt["next_sequence"].clone()),
        (json!(true), json!(false), Value::Null, json!(1), json!(3)), "{receipt}");
    let members = receipt["local_activities"].as_array().expect("members").clone();
    assert_eq!(members.iter().map(|member| member["sequence"].clone()).collect::<Vec<_>>(), vec![json!(1), json!(2)], "{receipt}");
    assert!(members.iter().all(|member| member["activity_execution_id"].is_string()), "{receipt}");

    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let scheduled = events(&history, "ActivityScheduled");
    assert_eq!(scheduled.len(), 2, "{history}");
    for (index, event) in scheduled.iter().enumerate() {
        let payload = &event["payload"];
        assert_eq!((payload["local_activity"].clone(), payload["sequence"].clone(), payload["activity_execution_id"].clone()),
            (json!(true), json!(index + 1), members[index]["activity_execution_id"].clone()), "{payload}");
        assert_eq!(payload["local_group_admission"]["checkpoint_id"], "group-1", "{payload}");
        assert_eq!(payload["local_group_admission"]["batch_fingerprint"], receipt["fingerprint"], "{payload}");
        assert_eq!(payload["parallel_group_path"].as_array().map(Vec::len), Some(1), "{payload}");
        assert!(payload.get("local_preparation").is_none(), "{payload}");
    }
    assert!(events(&history, "ActivityStarted").is_empty(), "{history}");

    // A retry of the same checkpoint answers its receipt; another commit at
    // the same position does not.
    let (status, again) = checkpoint_group(&app, &task, "group-1", 1, commands.clone()).await;
    assert_eq!((status, again["duplicate"].clone(), again["local_activities"].clone()), (StatusCode::OK, json!(true), receipt["local_activities"].clone()), "{again}");

    // Each member starts when prepared, and its outcome records once.
    for index in 0..2 {
        let descriptor = encoded(member("record_local_activity", 1, 2, index), index == 1);
        let (status, prepared) = prepare(&app, &task, index + 1, &format!("callback-{index}"), descriptor.clone()).await;
        assert_eq!(status, StatusCode::OK, "{prepared}");
        assert_eq!((prepared["prepared"].clone(), prepared["duplicate"].clone(), prepared["activity_execution_id"].clone()),
            (json!(true), json!(false), members[index as usize]["activity_execution_id"].clone()), "{prepared}");
        let (status, again) = prepare(&app, &task, index + 1, &format!("callback-{index}"), descriptor).await;
        assert_eq!((status, again["duplicate"].clone()), (StatusCode::OK, json!(true)), "{again}");
        let (status, recorded) = outcome(&app, &task, &prepared["activity_attempt_id"], 10 + index).await;
        assert_eq!((status, recorded["event_type"].clone()), (StatusCode::OK, json!("ActivityCompleted")), "{recorded}");
    }
    let (status, finished) = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{finished}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events(&history, "ActivityCompleted").len(), 2, "{history}");
    assert_eq!(events(&history, "WorkflowCompleted").len(), 1, "{history}");
}

/// A changed descriptor cannot start an admitted member, and an ungrouped
/// local, a selection group or a group of no prepared member is refused
/// before anything is recorded.
#[tokio::test]
async fn a_group_refuses_what_it_cannot_admit() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "group-worker", json!(["cooperative_cancellation", PREPARED, GROUPS])).await;
    let run = start(&app, "group-refusals").await;
    let task = claim(&app, "group-worker").await;

    let mut ungrouped = member("prepare_local_activity", 1, 1, 0);
    ungrouped.as_object_mut().unwrap().retain(|key, _| !key.starts_with("parallel_group"));
    let mut selection = member("prepare_local_activity", 1, 1, 0);
    selection["parallel_group_path"][0]["parallel_group_mode"] = json!("first");
    let marker = json!({"type":"record_version_marker","change_id":"c","version":1,"min_supported":1,"max_supported":1});
    for commands in [json!([ungrouped]), json!([selection]), json!([marker])] {
        let (status, refused) = checkpoint_group(&app, &task, "refused", 1, commands.clone()).await;
        assert_eq!((status, refused["checkpointed"].clone(), refused["reason"].clone()),
            (StatusCode::CONFLICT, json!(false), json!("invalid_local_activity_checkpoint_commands")), "{commands}: {refused}");
    }
    // A group at the wrong position is refused too.
    let (status, refused) = checkpoint_group(&app, &task, "late", 2, json!([member("prepare_local_activity", 2, 1, 0)])).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_checkpoint_sequence_mismatch")), "{refused}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(events(&history, "ActivityScheduled").is_empty(), "{history}");

    let (status, receipt) = checkpoint_group(&app, &task, "group-1", 1, json!([member("prepare_local_activity", 1, 1, 0)])).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let mut changed = member("record_local_activity", 1, 1, 0);
    changed["start_to_close_timeout"] = json!(30);
    let (status, refused) = prepare(&app, &task, 1, "callback", changed).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_group_admission_mismatch")), "{refused}");
    // An ungrouped prepare of an admitted member is not a group member.
    let mut plain = member("record_local_activity", 1, 1, 0);
    plain.as_object_mut().unwrap().retain(|key, _| !key.starts_with("parallel_group"));
    let (status, refused) = prepare(&app, &task, 1, "callback", plain).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_previous_attempt_unresolved")), "{refused}");
}

/// A claim issued to a worker that did not register groups is refused with
/// PHP's group refusal, before anything is recorded.
#[tokio::test]
async fn a_group_needs_a_claim_issued_with_groups() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "prepared-only", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "group-capability").await;
    let task = claim(&app, "prepared-only").await;
    let (status, refused) = checkpoint_group(&app, &task, "group-1", 1, json!([member("prepare_local_activity", 1, 1, 0)])).await;
    assert_eq!((status, refused["reason"].clone(), refused["required_capability"].clone()),
        (StatusCode::CONFLICT, json!("prepared_local_activity_groups_not_supported"), json!(GROUPS)), "{refused}");
    assert_eq!(refused["unavailable"], json!(["worker_claim_capability"]), "{refused}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(events(&history, "ActivityScheduled").is_empty(), "{history}");
}

async fn recover(app: &Router, task: &Value, sequence: i64, descriptor: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/local-activities/recover", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"sequence":sequence,"descriptor":descriptor}),
        "1.20").await
}

/// A member with a retry policy, as `kind`.
fn retrying(kind: &str, index: i64) -> Value {
    let mut command = member(kind, 1, 2, index);
    command["retry_policy"] = json!({"max_attempts":3,"backoff_seconds":[0]});
    command
}

/// A lost claim leaves both members running. Recovering the first releases
/// the claim to its retry task; recovering the second there releases that
/// one in turn. The final claim then prepares both retries: the second's
/// own, and the first's through the group's chain of recoveries.
#[tokio::test]
async fn a_sibling_recovery_hands_the_earlier_retry_to_the_final_claim() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "lost-worker", json!(["cooperative_cancellation", PREPARED, GROUPS])).await;
    register(&app, "next-worker", json!(["cooperative_cancellation", PREPARED, GROUPS])).await;
    start(&app, "group-sibling-chain").await;
    let task = claim(&app, "lost-worker").await;
    let (status, receipt) = checkpoint_group(&app, &task, "group-1", 1,
        json!([retrying("prepare_local_activity", 0), retrying("prepare_local_activity", 1)])).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let mut attempts = Vec::new();
    for index in 0..2 {
        let (status, prepared) = prepare(&app, &task, index + 1, &format!("first-{index}"), retrying("record_local_activity", index)).await;
        assert_eq!(status, StatusCode::OK, "{prepared}");
        attempts.push(prepared["activity_attempt_id"].as_str().unwrap().to_owned());
    }
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
        task["task_id"].as_str().unwrap()))).await;
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE activity_attempts SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id IN ('{}','{}')",
        attempts[0], attempts[1]))).await;

    let next = claim(&app, "next-worker").await;
    let (status, first) = recover(&app, &next, 1, retrying("record_local_activity", 0)).await;
    assert_eq!((status, first["event_type"].clone(), first["claim_released"].clone()), (StatusCode::OK, json!("ActivityRetryScheduled"), json!(true)), "{first}");
    let hop = claim(&app, "next-worker").await;
    assert_eq!(json!([hop["task_id"].clone()]), first["created_task_ids"], "{hop}");
    let (status, second) = recover(&app, &hop, 2, retrying("record_local_activity", 1)).await;
    assert_eq!((status, second["event_type"].clone(), second["claim_released"].clone()), (StatusCode::OK, json!("ActivityRetryScheduled"), json!(true)), "{second}");
    let last = claim(&app, "next-worker").await;
    assert_eq!(json!([last["task_id"].clone()]), second["created_task_ids"], "{last}");

    for index in 0..2 {
        let (status, retried) = prepare(&app, &last, index + 1, &format!("second-{index}"), retrying("record_local_activity", index)).await;
        assert_eq!((status, retried["attempt_number"].clone()), (StatusCode::OK, json!(2)), "member {index}: {retried}");
    }
}
