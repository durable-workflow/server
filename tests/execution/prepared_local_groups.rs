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

#[tokio::test]
async fn a_group_takes_several_large_arguments() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "group-worker", json!(["cooperative_cancellation", PREPARED, GROUPS])).await;
    start(&app, "group-large").await;
    let task = claim(&app, "group-worker").await;
    let commands: Vec<Value> = (0..2).map(|index| {
        let mut command = member("prepare_local_activity", 1, 2, index);
        command["arguments"] = envelope(Payload::Array(vec![Payload::String("x".repeat(1_200_000))]));
        command
    }).collect();
    let (status, receipt) = checkpoint_group(&app, &task, "group-1", 1, json!(commands)).await;
    assert_eq!((status, &receipt["checkpointed"]), (StatusCode::OK, &json!(true)), "{receipt}");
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
    // Nor can a local activity be in a race, also not as a group in it.
    let mut race = member("prepare_local_activity", 1, 1, 0);
    let mut around = entry(1, 1, 0);
    for (field, value) in [("parallel_group_id", json!("select-activities:1:1")), ("parallel_group_mode", json!("select")),
        ("selection_member_key", json!("local")), ("selection_member_index", json!(0)), ("selection_member_base_sequence", json!(1)),
        ("selection_member_size", json!(1)), ("selection_member_kind", json!("activity"))]
    {
        around[field] = value;
    }
    race["parallel_group_path"] = json!([around, entry(1, 1, 0)]);
    let marker = json!({"type":"record_version_marker","change_id":"c","version":1,"min_supported":1,"max_supported":1});
    for commands in [json!([ungrouped]), json!([selection]), json!([race]), json!([marker])] {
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

/// A lost claim leaves both members running. The next worker recovers them in
/// one task, each with its own retry, and the last one ends that task. The
/// task after it prepares both retries.
#[tokio::test]
async fn the_members_of_a_lost_claim_are_recovered_in_one_task() {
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
    assert_eq!((status, first["event_type"].clone(), first["claim_released"].clone()), (StatusCode::OK, json!("ActivityRetryScheduled"), json!(false)), "{first}");
    assert_eq!(first["created_task_ids"].as_array().unwrap().len(), 1, "{first}");
    let (status, second) = recover(&app, &next, 2, retrying("record_local_activity", 1)).await;
    assert_eq!((status, second["event_type"].clone(), second["claim_released"].clone()), (StatusCode::OK, json!("ActivityRetryScheduled"), json!(true)), "{second}");
    let last = claim(&app, "next-worker").await;
    assert!([&first, &second].iter().any(|ended| ended["created_task_ids"] == json!([last["task_id"]])), "{last}");

    for index in 0..2 {
        let (status, retried) = prepare(&app, &last, index + 1, &format!("second-{index}"), retrying("record_local_activity", index)).await;
        assert_eq!((status, retried["attempt_number"].clone()), (StatusCode::OK, json!(2)), "member {index}: {retried}");
    }
}

/// One member gets a retry while the other one still runs. The task goes on
/// until the other one has ended too, so its end is recorded as it was, also
/// with its only attempt, and it never runs again. That holds for a time limit,
/// too, whether the worker's late report ends the attempt or the Server itself.
#[tokio::test]
async fn a_retry_leaves_the_task_to_the_member_that_still_runs() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "group-worker", json!(["cooperative_cancellation", PREPARED, GROUPS])).await;
    for (case, retried, attempts, pause, limit) in [
        ("the first fails", 0, 3, 3, ""), ("the second fails", 1, 3, 3, ""), ("one attempt", 0, 1, 3, ""),
        ("the retry is due", 0, 1, 0, ""), ("a late report", 0, 1, 3, "report"), ("a time limit", 0, 1, 3, "Server"),
    ] {
        let other = 1 - retried;
        let run = start(&app, &case.replace(' ', "-")).await;
        let shape = |kind: &str, index: i64| {
            let mut command = member(kind, 1, 2, index);
            command["retry_policy"] = json!({"max_attempts":if index == retried { 2 } else { attempts },"backoff_seconds":[pause]});
            command
        };
        let task = claim(&app, "group-worker").await;
        let (status, body) = checkpoint_group(&app, &task, "group-1", 1, json!([shape("prepare_local_activity", 0), shape("prepare_local_activity", 1)])).await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        let mut running = Vec::new();
        for index in 0..2 {
            let (status, prepared) = prepare(&app, &task, index + 1, &format!("first-{index}"), shape("record_local_activity", index)).await;
            assert_eq!(status, StatusCode::OK, "{case}: {prepared}");
            running.push(prepared["activity_attempt_id"].clone());
        }
        if !limit.is_empty() {
            database.execute(sqlx::AssertSqlSafe(format!("UPDATE activity_executions SET close_deadline_at='2000-01-01 00:00:00.000000' WHERE current_attempt_id='{}'",
                running[retried as usize].as_str().unwrap()))).await;
        }
        let ends = |index: i64, report: Value| prepared_local_activities::operate(&app, &task, &running[index as usize], "outcome", json!({"report":report}));
        let failed = json!({"outcome":"failed","message":"boom","exception_type":"Flaky"});
        let (mut status, mut first) = (StatusCode::CONFLICT, json!({}));
        if limit == "Server" {
            tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        } else {
            (status, first) = ends(retried, failed.clone()).await;
        }
        // The Server's own pass may come before a late report.
        let reported = limit.is_empty() || status == StatusCode::OK;
        if reported {
            assert_eq!((status, &first["event_type"], &first["claim_released"]), (StatusCode::OK, &json!("ActivityRetryScheduled"), &json!(false)), "{case}: {first}");
        } else {
            let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
            first["created_task_ids"] = json!([events(&history, "ActivityRetryScheduled")[0]["payload"]["retry_task_id"]]);
        }
        assert_eq!(first["created_task_ids"].as_array().unwrap().len(), 1, "{case}: {first}");
        assert!(claim(&app, "group-worker").await.is_null(), "{case}: nobody else gets the retry's task meanwhile");
        if reported {
            let (_, again) = ends(retried, failed).await;
            assert_eq!((&again["duplicate"], &again["claim_released"], &again["created_task_ids"]), (&json!(true), &json!(false), &first["created_task_ids"]), "{case}: {again}");
        }

        let (status, body) = ends(other, json!({"outcome":"completed","result":envelope(Payload::Long(7))})).await;
        assert_eq!((status, &body["event_type"], &body["claim_released"]), (StatusCode::OK, &json!("ActivityCompleted"), &json!(false)), "{case}: {body}");
        let task = if pause == 0 {
            task
        } else {
            let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
                json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
                    "failure":{"type":"WorkflowTaskWaitingForHistory","message":"waiting"}}), "1.20").await;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            let mut next = Value::Null;
            for _ in 0..3 {
                next = claim(&app, "group-worker").await;
                if !next.is_null() { break }
            }
            assert_eq!(json!([next["task_id"]]), first["created_task_ids"], "{case}");
            next
        };
        let (status, second) = prepare(&app, &task, retried + 1, "second", shape("record_local_activity", retried)).await;
        assert_eq!((status, &second["attempt_number"]), (StatusCode::OK, &json!(2)), "{case}: {second}");
        let (status, body) = prepared_local_activities::operate(&app, &task, &second["activity_attempt_id"], "outcome",
            json!({"report":{"outcome":"completed","result":envelope(Payload::Long(8))}})).await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        steps_before_cancellation::completes(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let of = |kind: &str, index: i64| events(&history, kind).iter().filter(|event| event["payload"]["sequence"] == index + 1).count();
        assert_eq!((of("ActivityStarted", other), of("ActivityCompleted", other)), (1, 1), "{case}: {history}");
        assert_eq!((of("ActivityStarted", retried), of("ActivityCompleted", retried)), (2, 1), "{case}: {history}");
    }
}

/// A cancelled run runs two local activities in its shield, and the Server
/// holds an ordinary one back until the workflow has answered. One local
/// activity gets a retry with a long pause, and the other one succeeds after
/// it. However the worker then ends its task, the ordinary activity is free at
/// once, not only after the pause. A child and a timer that the workflow started
/// with it wake the workflow as soon as they end, too.
#[tokio::test]
async fn a_held_activity_doesnt_wait_for_a_local_retry() {
    use steps_before_cancellation::{cancel, clean, completes, opens};
    for answer in ["waits", "takes another step"] {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        register(&app, "group-worker", json!(["cooperative_cancellation", "cancellation_scopes", PREPARED, GROUPS])).await;
        let token = strict_cleanup_activities::registers(&app, "first", false).await;
        start(&app, "held-beside").await;
        let task = claim(&app, "group-worker").await;
        let shield = opens(&app, &task, 1, "root", true).await;
        completes(&app, &task, json!([clean(), {"type":"start_child_workflow","workflow_type":"echo","arguments":envelope(Payload::Array(vec![]))},
            {"type":"start_timer","delay_seconds":2}])).await;
        let child = claim(&app, "group-worker").await;
        cancel(&app, &database, "held-beside").await;
        let task = claim(&app, "group-worker").await;
        let shape = |kind: &str, index: i64| {
            let mut command = scoped(member(kind, 5, 2, index), Some(&shield));
            command["retry_policy"] = json!({"max_attempts":2,"backoff_seconds":[60]});
            command
        };
        let (status, body) = checkpoint_group(&app, &task, "group-1", 5, json!([shape("prepare_local_activity", 0), shape("prepare_local_activity", 1)])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut running = Vec::new();
        for index in 0..2 {
            let (status, prepared) = prepare(&app, &task, index + 5, &format!("first-{index}"), shape("record_local_activity", index)).await;
            assert_eq!(status, StatusCode::OK, "{prepared}");
            running.push(prepared["activity_attempt_id"].clone());
        }
        for (attempt, report, ended) in [(&running[0], json!({"outcome":"failed","message":"boom","exception_type":"Flaky"}), "ActivityRetryScheduled"),
            (&running[1], json!({"outcome":"completed","result":envelope(Payload::Long(7))}), "ActivityCompleted")]
        {
            let (status, body) = prepared_local_activities::operate(&app, &task, attempt, "outcome", json!({"report":report})).await;
            assert_eq!((status, &body["event_type"], &body["claim_released"]), (StatusCode::OK, &json!(ended), &json!(false)), "{body}");
        }
        reserved_before_cancellation::takes_nothing(&app, "first", &token, "the workflow hasn't answered yet").await;
        if answer == "waits" {
            reserved_before_cancellation::waits(&app, &task).await;
        } else {
            completes(&app, &task, json!([scoped(json!({"type":"start_timer","delay_seconds":3600}), Some(&shield))])).await;
            // The workflow can still take the cancellation at the new step, so
            // the next task is there at once.
            reserved_before_cancellation::waits(&app, &claim(&app, "group-worker").await).await;
        }
        let began = std::time::Instant::now();
        let ordinary = reserved_before_cancellation::takes(&app, "first", &token).await;
        assert_eq!(ordinary["activity_type"], "clean", "{answer}: {ordinary}");
        assert!(began.elapsed().as_secs() < 2, "{answer}: it came after {:?}", began.elapsed());
        completes(&app, &child, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        // Both can end before the worker asks, and share its task then.
        let mut missing = vec!["ChildRunCompleted", "TimerFired"];
        while !missing.is_empty() {
            let task = claim(&app, "group-worker").await;
            assert!(began.elapsed().as_secs() < 20, "{answer}: these didn't wake the workflow: {missing:?}");
            if task.is_object() {
                let seen = task["history_events"].as_array().unwrap();
                missing.retain(|kind| !seen.iter().any(|event| event["event_type"] == *kind));
                reserved_before_cancellation::waits(&app, &task).await;
            }
        }
    }
}

/// Both members get a retry. The last one to end frees the worker.
#[tokio::test]
async fn the_last_retry_ends_the_task() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "group-worker", json!(["cooperative_cancellation", PREPARED, GROUPS])).await;
    start(&app, "both-fail").await;
    let task = claim(&app, "group-worker").await;
    checkpoint_group(&app, &task, "group-1", 1, json!([retrying("prepare_local_activity", 0), retrying("prepare_local_activity", 1)])).await;
    let mut running = Vec::new();
    for index in 0..2 {
        running.push(prepare(&app, &task, index + 1, &format!("first-{index}"), retrying("record_local_activity", index)).await.1["activity_attempt_id"].clone());
    }
    for (attempt, released) in running.iter().zip([false, true]) {
        let (status, body) = prepared_local_activities::operate(&app, &task, attempt, "outcome",
            json!({"report":{"outcome":"failed","message":"boom","exception_type":"Flaky"}})).await;
        assert_eq!((status, &body["event_type"], &body["claim_released"]), (StatusCode::OK, &json!("ActivityRetryScheduled"), &json!(released)), "{body}");
    }
    let next = claim(&app, "group-worker").await;
    for index in 0..2 {
        let (status, second) = prepare(&app, &next, index + 1, &format!("second-{index}"), retrying("record_local_activity", index)).await;
        assert_eq!((status, &second["attempt_number"]), (StatusCode::OK, &json!(2)), "{second}");
    }
}

/// A member's retry task ends without the attempt, because the worker did
/// something else in it. The run's next task starts that member's attempt.
#[tokio::test]
async fn a_members_retry_goes_on_after_its_task_was_completed_with_something_else() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "group-worker", json!(["cooperative_cancellation", PREPARED, GROUPS])).await;
    start(&app, "group-retry-task").await;
    let task = claim(&app, "group-worker").await;
    let (status, receipt) = checkpoint_group(&app, &task, "group-1", 1,
        json!([retrying("prepare_local_activity", 0), retrying("prepare_local_activity", 1)])).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    for (index, report) in [(0, json!({"outcome":"completed","result":envelope(Payload::Long(1))})),
        (1, json!({"outcome":"failed","message":"boom","exception_type":"Flaky"}))]
    {
        let (status, prepared) = prepare(&app, &task, index + 1, &format!("first-{index}"), retrying("record_local_activity", index)).await;
        assert_eq!(status, StatusCode::OK, "{prepared}");
        let (status, ended) = prepared_local_activities::operate(&app, &task, &prepared["activity_attempt_id"], "outcome", json!({"report":report})).await;
        assert_eq!(status, StatusCode::OK, "{ended}");
    }
    let own = claim(&app, "group-worker").await;
    steps_before_cancellation::completes(&app, &own, json!([{"type":"start_timer","delay_seconds":1}])).await;
    let mut next = Value::Null;
    for _ in 0..3 {
        next = claim(&app, "group-worker").await;
        if !next.is_null() { break }
    }
    assert_ne!(next["task_id"], own["task_id"], "{next}");
    let (status, second) = prepare(&app, &next, 2, "second-1", retrying("record_local_activity", 1)).await;
    assert_eq!((status, second["attempt_number"].clone()), (StatusCode::OK, json!(2)), "{second}");
}

/// Another step ends while the first member's attempt runs, so a task comes
/// before that member's retry is due. The second one fails in it, and its retry
/// is due first. A worker that asks for the
/// members in their order ends that task as a wait. Each member still has its
/// next attempt once, when the first one's task comes.
#[tokio::test]
async fn a_member_that_waits_for_the_one_before_it_still_has_its_retry() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let registered = request_protocol(&app, "POST", "/api/worker/register",
        json!({"worker_id":"group-worker","task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":["a"],"capabilities":["cooperative_cancellation", PREPARED, GROUPS]}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    let completed = json!({"outcome":"completed","result":envelope(Payload::Long(1))});
    let failed = json!({"outcome":"failed","message":"boom","exception_type":"Flaky"});
    for (workflow, first_ends) in [("first-succeeds", &completed), ("first-gives-up", &failed)] {
        let run = start(&app, workflow).await;
        let claims = || async {
            for _ in 0..3 {
                let task = claim(&app, "group-worker").await;
                if !task.is_null() { return task }
            }
            panic!("{workflow}: no task");
        };
        let shape = |kind: &str, index: i64| {
            let mut command = member(kind, 2, 2, index);
            command["retry_policy"] = json!({"max_attempts":2,"backoff_seconds":[if index == 0 { 4 } else { 0 }]});
            command
        };
        let call = |task: &Value, route: &str, fields: Value| {
            let (app, mut body) = (app.clone(), json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]}));
            body.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
            let path = format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap());
            async move { request_protocol(&app, "POST", &path, body, "1.20").await }
        };
        let asks = |task: &Value, index: i64, attempt: &str| call(task, "local-activities/prepare",
            json!({"sequence":index + 2,"worker_attempt_id":format!("{attempt}-{index}"),"descriptor":shape("record_local_activity", index)}));
        let ends = |task: &Value, attempt: &Value, report: &Value| call(task,
            &format!("local-activities/{}/outcome", attempt["activity_attempt_id"].as_str().unwrap()), json!({"report":report}));

        let task = claims().await;
        let (status, body) = call(&task, "local-activities/checkpoint", json!({"checkpoint_id":"step","start_sequence":1,
            "commands":[{"type":"schedule_activity","activity_type":"a","arguments":envelope(Payload::Array(vec![]))}]})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = checkpoint_group(&app, &task, "group-1", 2, json!([shape("prepare_local_activity", 0), shape("prepare_local_activity", 1)])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, attempt) = asks(&task, 0, "first").await;
        let polled = request_protocol(&app, "POST", "/api/worker/activity-tasks/poll",
            json!({"worker_id":"group-worker","task_queue":"test","timeout_seconds":2}), "1.20").await;
        redrive::complete_activity(&app, &polled.1["task"]).await;
        let (status, body) = ends(&task, &attempt, &failed).await;
        assert_eq!((status, &body["event_type"]), (StatusCode::OK, &json!("ActivityRetryScheduled")), "{body}");

        let woken = claims().await;
        let (_, early) = asks(&woken, 0, "second").await;
        assert_eq!(early["reason"], "local_activity_retry_not_due", "{early}");
        let (_, attempt) = asks(&woken, 1, "first").await;
        let (status, body) = ends(&woken, &attempt, &failed).await;
        assert_eq!((status, &body["event_type"]), (StatusCode::OK, &json!("ActivityRetryScheduled")), "{body}");

        let second = claims().await;
        assert_eq!(body["created_task_ids"], json!([second["task_id"]]), "the second member's task");
        let (_, early) = asks(&second, 0, "second").await;
        assert_eq!(early["reason"], "local_activity_retry_not_due", "{early}");
        let (status, body) = call(&second, "fail", json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"waiting"}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let task = claims().await;
        for (index, report) in [(0, first_ends), (1, &completed)] {
            let (status, attempt) = asks(&task, index, "second").await;
            assert_eq!((status, &attempt["attempt_number"]), (StatusCode::OK, &json!(2)), "{workflow}, member {index}: {attempt}");
            let (status, body) = ends(&task, &attempt, report).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        steps_before_cancellation::completes(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let events = history.as_array().unwrap();
        for sequence in [2, 3] {
            let starts = events.iter().filter(|event| event["event_type"] == "ActivityStarted" && event["payload"]["sequence"] == sequence).count();
            assert_eq!(starts, 2, "{workflow}, sequence {sequence}: {history}");
        }
        assert_eq!(events.last().unwrap()["event_type"], "WorkflowCompleted", "{workflow}: {history}");
    }
}

fn plain(kind: &str, scope: Option<&str>) -> Value {
    let mut command = member(kind, 1, 1, 0);
    command.as_object_mut().unwrap().retain(|key, _| !key.starts_with("parallel_group"));
    scoped(command, scope)
}

/// A member of a group that has more than local activities.
fn beside_a_timer(mut command: Value, base: i64, index: i64) -> Value {
    let mut entry = entry(base, 2, index);
    entry["parallel_group_id"] = json!(format!("parallel-calls:{base}:2"));
    entry["parallel_group_kind"] = json!("mixed");
    command.as_object_mut().unwrap().extend(entry.as_object().unwrap().clone());
    command["parallel_group_path"] = json!([entry]);
    command
}

fn scoped(mut command: Value, scope: Option<&str>) -> Value {
    if let Some(scope) = scope {
        command["cancellation_scope_id"] = json!(scope);
    }
    command
}

/// The cleanup of a cancelled run can start local activities as it starts any
/// step: one, a group, a group with a timer, and a group in a scope that the
/// cleanup opened. They need no proof of their own, because the delivery is
/// in history (Server #2073).
#[tokio::test]
async fn a_cleanup_can_start_prepared_local_activities() {
    use steps_before_cancellation::{call, cancel, closes_cancelled, completes, delivers, opens};
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "group-worker", json!(["cooperative_cancellation", "cancellation_scopes", PREPARED, GROUPS])).await;
    for shape in ["single", "group", "mixed", "scope"] {
        let workflow = format!("cleanup-local-{shape}");
        let run = start(&app, &workflow).await["run_id"].clone();
        completes(&app, &claim(&app, "group-worker").await, json!([{"type":"start_timer","delay_seconds":3600}])).await;
        let request_id = cancel(&app, &database, &workflow).await;
        let task = claim(&app, "group-worker").await;
        let locals = json!([member("prepare_local_activity", 1, 2, 0), member("prepare_local_activity", 1, 2, 1)]);
        let (status, refused) = checkpoint_group(&app, &task, "early", 2, locals).await;
        assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_requested")), "before the delivery: {refused}");
        delivers(&app, &task, &request_id, 1).await;

        let opened = if shape == "scope" { Some(opens(&app, &task, 2, "root", false).await) } else { None };
        let scope = opened.as_deref();
        let first = if shape == "scope" { 3 } else { 2 };
        let started: Vec<(i64, Value)> = if shape == "single" {
            vec![(first, plain("record_local_activity", scope))]
        } else {
            let locals = if shape == "mixed" { 1 } else { 2 };
            let grouped = |kind: &str, index: i64| match shape {
                "mixed" => beside_a_timer(member(kind, first, 2, index), first, index),
                _ => scoped(member(kind, first, 2, index), scope),
            };
            let mut commands: Vec<Value> = (0..locals).map(|index| grouped("prepare_local_activity", index)).collect();
            if shape == "mixed" {
                commands.push(beside_a_timer(json!({"type":"start_timer","delay_seconds":1}), first, 1));
            }
            let (status, receipt) = checkpoint_group(&app, &task, "group-1", first, json!(commands)).await;
            assert_eq!((status, receipt["next_sequence"].clone()), (StatusCode::OK, json!(first + 2)), "{shape}: {receipt}");
            (0..locals).map(|index| (first + index, grouped("record_local_activity", index))).collect()
        };
        for (sequence, descriptor) in started {
            let (status, prepared) = prepare(&app, &task, sequence, &format!("callback-{sequence}"), descriptor).await;
            assert_eq!((status, prepared["prepared"].clone()), (StatusCode::OK, json!(true)), "{shape}: {prepared}");
            assert_eq!(prepared["cancellation_cleanup"]["request_id"], request_id, "{shape}: {prepared}");
            let route = format!("local-activities/{}/control", prepared["activity_attempt_id"].as_str().unwrap());
            let (_, control) = call(&app, &task, &route, json!({})).await;
            assert_ne!(control["reason"], "cancellation_requested", "{shape}: {control}");
            let (status, recorded) = outcome(&app, &task, &prepared["activity_attempt_id"], 7).await;
            assert_eq!((status, recorded["event_type"].clone()), (StatusCode::OK, json!("ActivityCompleted")), "{shape}: {recorded}");
        }
        if shape == "mixed" {
            let (status, waiting) = call(&app, &task, "fail",
                json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"the timer is still open"}})).await;
            assert_eq!(status, StatusCode::OK, "{waiting}");
            closes_cancelled(&app, &claim(&app, "group-worker").await).await;
        } else {
            closes_cancelled(&app, &task).await;
        }
        let history = run_history(&app, &json!(workflow), &run).await;
        assert!(events(&history, "ActivityCancelled").is_empty(), "{shape}: {history}");
        assert_eq!(events(&history, "WorkflowCancelled")[0]["payload"]["cancellation_cleanup"]["outcome"], "completed", "{shape}: {history}");
    }
}

/// A worker that is lost in the middle of such a group: the next one recovers
/// the first member and starts both, still in the cleanup.
#[tokio::test]
async fn another_worker_finishes_the_local_activities_of_a_cleanup() {
    use steps_before_cancellation::{cancel, closes_cancelled, completes, delivers};
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "lost-worker", json!(["cooperative_cancellation", PREPARED, GROUPS])).await;
    register(&app, "next-worker", json!(["cooperative_cancellation", PREPARED, GROUPS])).await;
    let run = start(&app, "cleanup-local-lost").await["run_id"].clone();
    completes(&app, &claim(&app, "lost-worker").await, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    let request_id = cancel(&app, &database, "cleanup-local-lost").await;
    let task = claim(&app, "lost-worker").await;
    delivers(&app, &task, &request_id, 1).await;
    let retrying = |kind: &str, index: i64| {
        let mut command = member(kind, 2, 2, index);
        command["retry_policy"] = json!({"max_attempts":3,"backoff_seconds":[0]});
        command
    };
    let (status, receipt) = checkpoint_group(&app, &task, "group-1", 2,
        json!([retrying("prepare_local_activity", 0), retrying("prepare_local_activity", 1)])).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let (status, prepared) = prepare(&app, &task, 2, "first", retrying("record_local_activity", 0)).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
        task["task_id"].as_str().unwrap()))).await;
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE activity_attempts SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
        prepared["activity_attempt_id"].as_str().unwrap()))).await;

    let next = claim(&app, "next-worker").await;
    let (status, recovered) = recover(&app, &next, 2, retrying("record_local_activity", 0)).await;
    assert_eq!((status, recovered["event_type"].clone()), (StatusCode::OK, json!("ActivityRetryScheduled")), "{recovered}");
    let last = claim(&app, "next-worker").await;
    for (index, attempt) in [(0, 2), (1, 1)] {
        let (status, prepared) = prepare(&app, &last, index + 2, &format!("second-{index}"), retrying("record_local_activity", index)).await;
        assert_eq!((status, prepared["attempt_number"].clone()), (StatusCode::OK, json!(attempt)), "member {index}: {prepared}");
        let (status, recorded) = outcome(&app, &last, &prepared["activity_attempt_id"], 7).await;
        assert_eq!(status, StatusCode::OK, "member {index}: {recorded}");
    }
    closes_cancelled(&app, &last).await;
    let history = run_history(&app, &json!("cleanup-local-lost"), &run).await;
    assert_eq!(events(&history, "ActivityCompleted").len(), 2, "{history}");
    assert!(events(&history, "ActivityCancelled").is_empty(), "{history}");
}

/// The cancellation can take the place of a group that never started. Go and
/// TypeScript count such a group as one step, the other SDKs count its
/// members, and the cleanup goes on after it either way.
#[tokio::test]
async fn a_cleanup_goes_on_after_a_group_that_never_started() {
    use steps_before_cancellation::{call, cancel, checkpoints, closes_cancelled, completes, effect, opens};
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for (runtime, next) in [("go", 3), ("typescript", 3), ("php", 5), ("python", 5), ("rust", 5)] {
        let registered = request_protocol(&app, "POST", "/api/worker/register",
            json!({"worker_id":"group-worker","task_queue":"test","runtime":runtime,"supported_workflow_types":["echo"],
                "supported_activity_types":[],"capabilities":["cooperative_cancellation", "cancellation_scopes", PREPARED, GROUPS]}), "1.20").await;
        assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
        for first in ["side effect", "local activity"] {
            let workflow = format!("cleanup-after-group-{runtime}-{}", first.replace(' ', "-"));
            start(&app, &workflow).await;
            completes(&app, &claim(&app, "group-worker").await, json!([{"type":"start_timer","delay_seconds":1}])).await;
            tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
            let request_id = cancel(&app, &database, &workflow).await;
            let task = claim(&app, "group-worker").await;
            let (status, delivered) = call(&app, &task, "deliver-cancellation",
                json!({"request_id":request_id,"sequence":2,"call_kind":"parallel","sequence_span":3})).await;
            assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{workflow}: {delivered}");
            if first == "side effect" {
                checkpoints(&app, &task, "before-scope", next, &json!([effect()])).await;
                opens(&app, &task, next + 1, "root", false).await;
            } else {
                let (status, prepared) = prepare(&app, &task, next, "callback", plain("record_local_activity", None)).await;
                assert_eq!((status, prepared["prepared"].clone()), (StatusCode::OK, json!(true)), "{workflow}: {prepared}");
                let (status, recorded) = outcome(&app, &task, &prepared["activity_attempt_id"], 7).await;
                assert_eq!(status, StatusCode::OK, "{workflow}: {recorded}");
            }
            closes_cancelled(&app, &task).await;
        }
    }
}

/// Server #2195: a shield holds the run's cancellation back, so its local
/// activities run like its other steps, without a proof of a delivery. The
/// shield is the cleanup after a cancelled scope, or it was open already when
/// the cancellation came, and in both cases a worker can be lost.
#[tokio::test]
async fn a_shield_runs_its_local_activities_in_a_cancelled_run() {
    use steps_before_cancellation::{call, cancel, closes_cancelled, completes, opens};
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for worker in ["lost-worker", "next-worker"] {
        register(&app, worker, json!(["cooperative_cancellation", "cancellation_scopes", PREPARED, GROUPS])).await;
    }
    for (opened_before, grouped, lost) in [(false, false, false), (false, true, false), (false, false, true), (false, true, true),
        (true, false, false), (true, true, false), (true, false, true), (true, true, true)]
    {
        let workflow = format!("shield-{opened_before}-{grouped}-{lost}");
        let run = start(&app, &workflow).await["run_id"].clone();
        let task = claim(&app, "lost-worker").await;
        let mut shield = opens(&app, &task, 1, "root", opened_before).await;
        let delay = if opened_before { 1 } else { 3600 };
        completes(&app, &task, json!([scoped(json!({"type":"start_timer","delay_seconds":delay}), Some(&shield))])).await;
        cancel(&app, &database, &workflow).await;
        let mut task = claim(&app, "lost-worker").await;
        let mut first = 3;
        if opened_before {
            let (status, waiting) = call(&app, &task, "fail",
                json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"the timer is still open"}})).await;
            assert_eq!(status, StatusCode::OK, "{waiting}");
            task = claim(&app, "lost-worker").await;
        } else {
            let history = run_history(&app, &json!(workflow), &run).await;
            let request_id = events(&history, "CancellationScopeRequested")[0]["payload"]["request_id"].clone();
            for route in ["prepare", "deliver"] {
                let (status, body) = call(&app, &task, &format!("cancellation-scopes/{route}"),
                    json!({"scope_id":shield,"request_id":request_id,"sequence":2,"call_kind":"timer"})).await;
                assert_eq!(status, StatusCode::OK, "{workflow}, {route}: {body}");
            }
            shield = opens(&app, &task, 3, "root", true).await;
            first = 4;
        }
        let local = |kind: &str, index: i64| {
            let command = if grouped { member(kind, first, 2, index) } else { plain(kind, None) };
            let mut command = scoped(command, Some(&shield));
            command["retry_policy"] = json!({"max_attempts":3,"backoff_seconds":[0]});
            command
        };
        let count = if grouped { 2 } else { 1 };
        if grouped {
            let (status, receipt) = checkpoint_group(&app, &task, "group-1", first,
                json!([local("prepare_local_activity", 0), local("prepare_local_activity", 1)])).await;
            assert_eq!(status, StatusCode::OK, "{workflow}: {receipt}");
        }
        if lost {
            let (status, prepared) = prepare(&app, &task, first, "first", local("record_local_activity", 0)).await;
            assert_eq!((status, prepared["prepared"].clone()), (StatusCode::OK, json!(true)), "{workflow}: {prepared}");
            for (table, id) in [("workflow_tasks", &task["task_id"]), ("activity_attempts", &prepared["activity_attempt_id"])] {
                database.execute(sqlx::AssertSqlSafe(format!("UPDATE {table} SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
                    id.as_str().unwrap()))).await;
            }
            let next = claim(&app, "next-worker").await;
            let (status, recovered) = recover(&app, &next, first, local("record_local_activity", 0)).await;
            assert_eq!((status, recovered["event_type"].clone()), (StatusCode::OK, json!("ActivityRetryScheduled")), "{workflow}: {recovered}");
            task = claim(&app, "next-worker").await;
        }
        for index in 0..count {
            let (status, prepared) = prepare(&app, &task, first + index, &format!("second-{index}"), local("record_local_activity", index)).await;
            assert_eq!((status, prepared["prepared"].clone()), (StatusCode::OK, json!(true)), "{workflow}, {index}: {prepared}");
            let route = format!("local-activities/{}/control", prepared["activity_attempt_id"].as_str().unwrap());
            let (_, control) = call(&app, &task, &route, json!({})).await;
            assert_ne!(control["reason"], "cancellation_requested", "{workflow}, {index}: {control}");
            let (status, recorded) = outcome(&app, &task, &prepared["activity_attempt_id"], 7).await;
            assert_eq!((status, recorded["event_type"].clone()), (StatusCode::OK, json!("ActivityCompleted")), "{workflow}, {index}: {recorded}");
        }
        if opened_before {
            // It ends in its shield, before it was given the cancellation, so
            // its own end counts (Server #2233).
            let ended = completes(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
            assert_eq!(ended["run_status"], "completed", "{workflow}: {ended}");
        } else {
            closes_cancelled(&app, &task).await;
        }
        let history = run_history(&app, &json!(workflow), &run).await;
        assert!(events(&history, "ActivityCancelled").is_empty(), "{workflow}: {history}");
    }
}

/// When a client cancels the run whose inner scope the workflow has cancelled.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RunCancelled {
    /// Never: the workflow cancels the outer scope too.
    Never,
    /// Before the cleanup starts its activities.
    Before,
    /// The first activity is done, the second one starts after it.
    Between,
    /// While the second one runs.
    During,
    /// The same, and its worker is lost, so another one takes the run over.
    Lost,
    /// After the cleanup.
    After,
}

/// The cleanup of a cancelled scope starts local activities, and then the
/// scope around it or the run is cancelled. The cleanup belongs to its own
/// scope, so it runs to its end. Its activities aren't members of the scope
/// either, whether each one started alone or all of them as a group.
#[tokio::test]
async fn the_cleanup_of_a_scope_outlives_a_later_cancellation_around_it() {
    use RunCancelled::*;
    use steps_before_cancellation::{call, cancel, closes_cancelled, completes, opens, payloads};
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for worker in ["lost-worker", "next-worker"] {
        let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":worker,"task_queue":"test","runtime":"php",
            "build_id":"build-1","supported_workflow_types":["echo"],"supported_activity_types":[],
            "capabilities":["cooperative_cancellation", "cancellation_scopes", "sticky_execution", PREPARED, GROUPS]}), "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    for (when, fails) in [(Never, false), (Never, true), (Before, false), (Between, false), (Between, true), (During, false), (Lost, false), (After, false)] {
        let by_client = when != Never;
        for (depth, grouped, cached) in [(2, true, false), (2, true, true), (3, true, true), (2, false, false)] {
            let workflow = format!("around-{when:?}-{fails}-{depth}-{grouped}-{cached}").to_lowercase();
            let run = start(&app, &workflow).await["run_id"].clone();
            let mut task = claim(&app, "lost-worker").await;
            let mut scopes = vec!["root".to_owned()];
            for sequence in 1..=depth {
                let scope = opens(&app, &task, sequence, scopes.last().unwrap(), false).await;
                scopes.push(scope);
            }
            let mut next = depth + 1;
            // From the inside out, each scope is cancelled while it waits, and
            // its cleanup runs the local activities.
            for level in (1..=depth).rev() {
                let scope = scopes[level as usize].clone();
                let outermost = level == 1;
                let timer = scoped(json!({"type":"start_timer","delay_seconds":3600}), Some(&scope));
                let request = json!({"type":"request_scope_cancellation","scope_id":scope});
                if !(outermost && by_client) {
                    let mut turn = json!({"commands":[timer, request]});
                    if cached {
                        turn["sticky_cache"] = json!({"worker_id":"lost-worker","workflow_id":workflow,"run_id":run,"build_id":"build-1","ttl_seconds":300});
                    }
                    let (status, body) = call(&app, &task, "complete", turn).await;
                    assert_eq!(status, StatusCode::OK, "{workflow}, level {level}: {body}");
                    task = claim(&app, "lost-worker").await;
                    assert_eq!(task["sticky_replay_mode"], if cached { "sticky_hit_expected" } else { "cold_replay" }, "{workflow}: {task}");
                }
                let at = next;
                next += if outermost && by_client { 1 } else { 2 };
                let history = run_history(&app, &json!(workflow), &run).await;
                let requested = payloads(&history, "CancellationScopeRequested").into_iter()
                    .find(|payload| payload["scope_id"] == json!(scope)).unwrap_or_else(|| panic!("{workflow}: {history}"));
                let mut delivered = Value::Null;
                for route in ["prepare", "deliver"] {
                    let (status, body) = call(&app, &task, &format!("cancellation-scopes/{route}"),
                        json!({"scope_id":scope,"request_id":requested["request_id"],"sequence":at,"call_kind":"timer"})).await;
                    assert_eq!(status, StatusCode::OK, "{workflow}, {route} at level {level}: {body}");
                    delivered = body;
                }
                assert_eq!(delivered["delivered"], true, "{workflow}, level {level}: {delivered}");

                let proof = json!({"scope_id":scope,"request_id":requested["request_id"],"delivery_history_event_id":delivered["history_event_id"]});
                let first = next;
                let local = |kind: &str, index: i64| {
                    let mut command = scoped(if grouped { member(kind, first, 2, index) } else { plain(kind, None) }, Some(&scope));
                    command["cancellation_cleanup"] = proof.clone();
                    command["retry_policy"] = json!({"max_attempts":3,"backoff_seconds":[0]});
                    command
                };
                if when == Before && level == 2 {
                    cancel(&app, &database, &workflow).await;
                }
                if grouped {
                    let (status, receipt) = checkpoint_group(&app, &task, &format!("group-{level}"), first,
                        json!([local("prepare_local_activity", 0), local("prepare_local_activity", 1)])).await;
                    assert_eq!(status, StatusCode::OK, "{workflow}, level {level}: {receipt}");
                }
                for index in 0..2 {
                    if when == Between && level == 2 && index == 1 {
                        cancel(&app, &database, &workflow).await;
                    }
                    let (status, mut prepared) = prepare(&app, &task, first + index, &format!("first-{level}-{index}"), local("record_local_activity", index)).await;
                    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{workflow}, level {level}, {index}: {prepared}");
                    if matches!(when, During | Lost) && level == 2 && index == 1 {
                        cancel(&app, &database, &workflow).await;
                        let (_, control) = call(&app, &task, &format!("local-activities/{}/control", prepared["activity_attempt_id"].as_str().unwrap()),
                            json!({"renew_lease":true})).await;
                        assert_eq!(control["active"], true, "{workflow}: {control}");
                        if when == Lost {
                            for (table, id) in [("workflow_tasks", &task["task_id"]), ("activity_attempts", &prepared["activity_attempt_id"])] {
                                database.execute(sqlx::AssertSqlSafe(format!("UPDATE {table} SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
                                    id.as_str().unwrap()))).await;
                            }
                            let taken = claim(&app, "next-worker").await;
                            let (status, recovered) = recover(&app, &taken, first + index, local("record_local_activity", index)).await;
                            assert_eq!((status, &recovered["event_type"]), (StatusCode::OK, &json!("ActivityRetryScheduled")), "{workflow}: {recovered}");
                            task = claim(&app, "next-worker").await;
                            (_, prepared) = prepare(&app, &task, first + index, "second", local("record_local_activity", index)).await;
                            assert_eq!(prepared["attempt_number"], 2, "{workflow}: {prepared}");
                        }
                    }
                    let recorded = if fails && index == 1 {
                        call(&app, &task, &format!("local-activities/{}/outcome", prepared["activity_attempt_id"].as_str().unwrap()),
                            json!({"report":{"outcome":"failed","message":"no","non_retryable":true}})).await
                    } else {
                        outcome(&app, &task, &prepared["activity_attempt_id"], index).await
                    };
                    let expected = if fails && index == 1 { "ActivityFailed" } else { "ActivityCompleted" };
                    assert_eq!((recorded.0, &recorded.1["event_type"]), (StatusCode::OK, &json!(expected)), "{workflow}, level {level}, {index}: {}", recorded.1);
                }
                next += 2;
                if when == After && level == 2 {
                    cancel(&app, &database, &workflow).await;
                }
            }
            if by_client {
                closes_cancelled(&app, &task).await;
            } else {
                let ended = completes(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
                assert_eq!(ended["run_status"], "completed", "{workflow}: {ended}");
            }
            // Every step ran to its end once, and none was taken for a member.
            let history = run_history(&app, &json!(workflow), &run).await;
            assert!(events(&history, "ActivityCancelled").is_empty(), "{workflow}: {history}");
            let ended = events(&history, "ActivityCompleted").len() + events(&history, "ActivityFailed").len();
            assert_eq!((events(&history, "ActivityScheduled").len(), ended), (2 * depth as usize, 2 * depth as usize), "{workflow}: {history}");
            for prepared in payloads(&history, "CancellationScopeDeliveryPrepared") {
                assert_eq!(prepared["activity_members"], json!([]), "{workflow}: {prepared}");
            }
        }
    }
}

/// The same for the other steps that such a cleanup takes: an activity that
/// runs, one that waits for its worker, a child and a timer. The run's
/// cancellation stops none of them, and reaches the workflow after them.
#[tokio::test]
async fn the_ordinary_steps_of_a_scopes_cleanup_outlive_the_runs_cancellation() {
    use steps_before_cancellation::{call, cancel, clean, closes_cancelled, completes, delivers, opens, payloads};
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    steps_before_cancellation::worker(&app).await;
    let run = start(&app, "ordinary-cleanup").await["run_id"].clone();
    let task = steps_before_cancellation::claim(&app, &run).await;
    let scope = opens(&app, &task, 1, "root", false).await;
    completes(&app, &task, json!([scoped(json!({"type":"start_timer","delay_seconds":3600}), Some(&scope)),
        {"type":"request_scope_cancellation","scope_id":scope}])).await;
    let task = steps_before_cancellation::claim(&app, &run).await;
    let history = run_history(&app, &json!("ordinary-cleanup"), &run).await;
    let request = payloads(&history, "CancellationScopeRequested")[0]["request_id"].clone();
    let mut delivered = Value::Null;
    for route in ["prepare", "deliver"] {
        let (status, body) = call(&app, &task, &format!("cancellation-scopes/{route}"),
            json!({"scope_id":scope,"request_id":request,"sequence":2,"call_kind":"timer"})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        delivered = body;
    }
    let mut timer = scoped(json!({"type":"start_timer","delay_seconds":1}), Some(&scope));
    timer["cancellation_cleanup"] = json!({"scope_id":scope,"request_id":request,"delivery_history_event_id":delivered["history_event_id"]});
    completes(&app, &task, json!([clean(), clean(), {"type":"start_child_workflow","workflow_type":"echo","arguments":envelope(Payload::Array(vec![]))}, timer])).await;
    let running = cooperative_poll(&app, "activity").await;
    let child = cooperative_poll(&app, "workflow").await;
    assert_ne!(child["run_id"], run, "{child}");
    let cancelled = cancel(&app, &database, "ordinary-cleanup").await;
    redrive::complete_activity(&app, &running).await;
    completes(&app, &child, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    // Until every step has ended, the workflow is in its cleanup and takes no
    // cancellation yet.
    let mut ended = Value::Null;
    for _ in 0..100 {
        let activity = cooperative_poll(&app, "activity").await;
        if activity.is_object() {
            redrive::complete_activity(&app, &activity).await;
        }
        let task = cooperative_poll(&app, "workflow").await;
        if task.is_null() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            continue;
        }
        ended = run_history(&app, &json!("ordinary-cleanup"), &run).await;
        if [("ActivityCompleted", 2), ("ChildRunCompleted", 1), ("TimerFired", 1)].iter().all(|(kind, times)| events(&ended, kind).len() == *times) {
            delivers(&app, &task, &cancelled, 8).await;
            closes_cancelled(&app, &task).await;
            break;
        }
        still_waiting(&app, &task).await;
    }
    for kind in ["ActivityCancelled", "ChildRunCancelled"] {
        assert!(events(&ended, kind).is_empty(), "{kind}: {ended}");
    }
    let closed = run_history(&app, &json!("ordinary-cleanup"), &run).await;
    assert_eq!(events(&closed, "WorkflowCancelled").len(), 1, "{closed}");
}

/// The run's cancellation is delivered first. Its cleanup opens a scope and
/// cancels that itself, and the scope's cleanup starts local activities with
/// the scope's proof. With the run's proof or none they are refused before
/// anything is recorded, a group as well as a single one.
#[tokio::test]
async fn a_scope_cancelled_in_the_runs_cleanup_has_a_cleanup_of_its_own() {
    use steps_before_cancellation::{call, cancel, closes_cancelled, completes, delivers, opens, payloads};
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "scope-worker", json!(["cooperative_cancellation", "cancellation_scopes", PREPARED, GROUPS])).await;
    for grouped in [true, false] {
        let workflow = format!("scope-in-cleanup-{grouped}");
        let run = start(&app, &workflow).await["run_id"].clone();
        let request = cancel(&app, &database, &workflow).await;
        let task = claim(&app, "scope-worker").await;
        delivers(&app, &task, &request, 1).await;
        let scope = opens(&app, &task, 2, "root", false).await;
        completes(&app, &task, json!([scoped(json!({"type":"start_timer","delay_seconds":3600}), Some(&scope)),
            {"type":"request_scope_cancellation","scope_id":scope}])).await;
        let task = claim(&app, "scope-worker").await;
        let history = run_history(&app, &json!(workflow), &run).await;
        let requested = payloads(&history, "CancellationScopeRequested")[0]["request_id"].clone();
        let mut delivered = Value::Null;
        for route in ["prepare", "deliver"] {
            let (status, body) = call(&app, &task, &format!("cancellation-scopes/{route}"),
                json!({"scope_id":scope,"request_id":requested,"sequence":3,"call_kind":"timer"})).await;
            assert_eq!(status, StatusCode::OK, "{workflow}, {route}: {body}");
            delivered = body;
        }
        let own = json!({"scope_id":scope,"request_id":requested,"delivery_history_event_id":delivered["history_event_id"]});
        let sql = "SELECT workflow_run_id, id FROM workflow_history_events WHERE event_type='CooperativeCancellationDelivered'";
        let deliveries = text_rows(&database, sql, sql, sql).await;
        let delivery = &deliveries.iter().find(|row| run == row.0.as_str()).expect("the run's delivery").1;
        let runs = json!({"request_id":request,"delivery_history_event_id":delivery});
        for (id, proof, admitted) in [("none", Value::Null, false), ("run", runs, false), ("own", own, true)] {
            let local = |kind: &str, index: i64| {
                let mut command = scoped(if grouped { member(kind, 5, 2, index) } else { plain(kind, None) }, Some(&scope));
                if !proof.is_null() {
                    command["cancellation_cleanup"] = proof.clone();
                }
                command
            };
            let expected = if admitted { (StatusCode::OK, Value::Null) } else { (StatusCode::CONFLICT, json!("operation_scope_cancellation_prepared")) };
            if grouped {
                let (status, body) = checkpoint_group(&app, &task, id, 5,
                    json!([local("prepare_local_activity", 0), local("prepare_local_activity", 1)])).await;
                assert_eq!((status, body["reason"].clone()), expected, "{workflow}, {id}: {body}");
            }
            if admitted || !grouped {
                for index in 0..2 {
                    let (status, body) = prepare(&app, &task, 5 + index, &format!("{id}-{index}"), local("record_local_activity", index)).await;
                    assert_eq!((status, body["reason"].clone()), expected, "{workflow}, {id}, {index}: {body}");
                    if !admitted {
                        break;
                    }
                    let (status, body) = outcome(&app, &task, &body["activity_attempt_id"], index).await;
                    assert_eq!(status, StatusCode::OK, "{workflow}, {id}, {index}: {body}");
                }
            }
            let history = run_history(&app, &json!(workflow), &run).await;
            assert_eq!(events(&history, "ActivityScheduled").len(), if admitted { 2 } else { 0 }, "{workflow}, {id}: {history}");
        }
        closes_cancelled(&app, &task).await;
    }
}

/// A run closes while a member runs and another hasn't started. Their
/// cancellations say that they were local activities, as their start does.
#[tokio::test]
async fn a_closing_run_records_its_open_members_as_local() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "group-worker", json!(["cooperative_cancellation", PREPARED, GROUPS])).await;
    for terminated in [true, false] {
        let workflow = format!("closing-{terminated}");
        let run = start(&app, &workflow).await;
        let task = claim(&app, "group-worker").await;
        let (status, body) = checkpoint_group(&app, &task, "group", 1,
            json!([member("prepare_local_activity", 1, 2, 0), member("prepare_local_activity", 1, 2, 1)])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = prepare(&app, &task, 1, "attempt", member("record_local_activity", 1, 2, 0)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = if terminated {
            request(&app, "POST", &format!("/api/workflows/{workflow}/terminate"), json!({"reason":"stop"})).await
        } else {
            finish_task(&app, &task, json!([{"type":"fail_workflow","message":"no","exception_class":"Broken"}])).await
        };
        assert!(status.is_success(), "{workflow}: {body}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let cancelled = events(&history, "ActivityCancelled");
        assert_eq!(cancelled.len(), 2, "{workflow}: {history}");
        for event in cancelled.into_iter().chain(events(&history, "ActivityScheduled")) {
            for part in [&event["payload"], &event["payload"]["activity"]] {
                assert_eq!((&part["local_activity"], &part["execution_mode"]), (&json!(true), &json!("local")), "{workflow}: {event}");
            }
        }
    }
}

/// A scope is cancelled while a group in it runs local activities. The control
/// of each only stops it. The worker prepares the delivery where the workflow
/// waits. Then the run closes as cancelled, after its cleanup.
#[tokio::test]
async fn a_scopes_cancellation_comes_where_the_workflow_waits_for_a_local_group() {
    use steps_before_cancellation::{call, cancel, checkpoints, clean, closes_cancelled, completes, finish_clean, opens};
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let registered = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":["clean","greet-0"],
        "capabilities":["cooperative_cancellation","cancellation_scopes",PREPARED,GROUPS]}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    // The members of each group, which starts at the second step, and the
    // local activity that hears of the cancellation first. A remote activity
    // that fails before the request decides its group: the workflow caught that
    // in the scope, and waits for its next step there.
    for (shape, members, asked) in [("all", ["local", "local"].as_slice(), 0), ("all", &["local", "local"], 1), ("beside-a-timer", &["local", "timer"], 0),
        ("beside-an-activity", &["local", "activity"], 0), ("group-in-a-group", &["local", "local", "timer"], 0),
        ("group-in-a-group", &["local", "local", "timer"], 1), ("failed", &["fails", "local"], 0),
        ("failed-group-in-a-group", &["local", "fails", "timer"], 0)]
    {
        let workflow = format!("{shape}-{asked}");
        let run = start(&app, &workflow).await["run_id"].clone();
        let task = claim(&app, "cleanup-worker").await;
        let scope = opens(&app, &task, 1, "root", false).await;
        let size = members.len() as i64;
        let step = |index: i64, preparing: bool| {
            let mut outer = entry(2, size, index);
            if shape != "all" {
                outer["parallel_group_id"] = json!(format!("parallel-calls:2:{size}"));
                outer["parallel_group_kind"] = json!("mixed");
            }
            let mut command = match members[index as usize] {
                "timer" => json!({"type":"start_timer","delay_seconds":3600}),
                "activity" | "fails" => plain("schedule_activity", None),
                _ => plain(if preparing { "prepare_local_activity" } else { "record_local_activity" }, None),
            };
            let path = if shape.ends_with("group-in-a-group") && index < 2 { json!([outer, entry(2, 2, index)]) } else { json!([outer]) };
            let nearest = path.as_array().unwrap().last().unwrap().as_object().unwrap().clone();
            command.as_object_mut().unwrap().extend(nearest);
            command["parallel_group_path"] = path;
            scoped(command, Some(&scope))
        };
        let commands: Vec<_> = (0..size).map(|index| step(index, true)).collect();
        let (status, receipt) = checkpoint_group(&app, &task, "group-1", 2, json!(commands)).await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {receipt}");
        let mut attempts = Vec::new();
        for index in (0..size).filter(|index| members[*index as usize] == "local") {
            let (status, prepared) = prepare(&app, &task, 2 + index, &format!("callback-{index}"), step(index, false)).await;
            assert_eq!(status, StatusCode::OK, "{workflow}: {prepared}");
            attempts.push(prepared["activity_attempt_id"].as_str().unwrap().to_owned());
        }
        let failed = members.contains(&"fails");
        if failed {
            let activity = cooperative_poll(&app, "activity").await;
            let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/fail", activity["task_id"].as_str().unwrap()),
                json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"],
                    "failure":{"message":"no","type":"No","non_retryable":true}}), "1.20").await;
            assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{workflow}: {body}");
        }
        let run_request = cancel(&app, &database, &workflow).await;
        attempts.rotate_left(asked);
        for attempt in &attempts {
            let (status, fenced) = call(&app, &task, &format!("local-activities/{attempt}/control"), json!({})).await;
            assert_eq!((status, &fenced["reason"], &fenced["fenced"]),
                (StatusCode::OK, &json!("cancellation_scope_requested"), &json!(true)), "{workflow}: {fenced}");
        }
        let history = run_history(&app, &json!(workflow), &run).await;
        assert!(events(&history, "CancellationScopeDeliveryPrepared").is_empty(), "{workflow}: {history}");
        // Only the worker knows where its workflow waits.
        let (kind, sequence, span) = if failed { ("activity", 2 + size, 1) } else { ("parallel", 2, size) };
        if failed {
            checkpoints(&app, &task, "after", sequence, &json!([scoped(plain("schedule_activity", None), Some(&scope))])).await;
        }
        let place = json!({"scope_id":scope,"request_id":events(&history, "CancellationScopeRequested")[0]["payload"]["request_id"],
            "sequence":sequence,"call_kind":kind,"sequence_span":span});
        for (route, done) in [("prepare", "prepared"), ("deliver", "delivered")] {
            let (status, answer) = call(&app, &task, &format!("cancellation-scopes/{route}"), place.clone()).await;
            assert_eq!((status, &answer[done]), (StatusCode::OK, &json!(true)), "{workflow}: {answer}");
        }
        // The cancellation leaves the scope, and the workflow cleans up.
        let (status, delivered) = call(&app, &task, "deliver-cancellation",
            json!({"request_id":run_request,"sequence":sequence + span,"call_kind":"cancellation_scope"})).await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{workflow}: {delivered}");
        completes(&app, &task, json!([clean()])).await;
        finish_clean(&app).await;
        closes_cancelled(&app, &claim(&app, "cleanup-worker").await).await;
        let history = run_history(&app, &json!(workflow), &run).await;
        let ended = events(&history, "ActivityCancelled").len() + events(&history, "TimerCancelled").len();
        assert_eq!(ended as i64, size, "{workflow}: {history}");
    }
}

/// The checkpoints before a local activity and before a group say on the run's
/// page what the Server refuses, as a completion and the checkpoint of a scope
/// do (.github#989).
#[tokio::test]
async fn a_refused_step_before_a_local_activity_is_named_on_the_run() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "group-worker", json!(["cooperative_cancellation", PREPARED, GROUPS])).await;
    for (route, members) in [("cancellation-scopes/checkpoint", 0), ("local-activities/checkpoint", 0), ("local-activities/checkpoint-group", 2)] {
        let workflow = format!("refused-before-{members}-{}", route.len());
        start(&app, &workflow).await;
        let task = claim(&app, "group-worker").await;
        assert_eq!(task["workflow_id"], workflow, "{task}");
        let mut commands = vec![json!({"type":"schedule_activity","activity_type":"","arguments":envelope(Payload::Array(vec![]))})];
        commands.extend((0..members).map(|index| member("prepare_local_activity", 2, members, index)));
        let (status, refused) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()),
            json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"checkpoint_id":"refused",
                "start_sequence":1,"commands":commands}), "1.20").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{route}: {refused}");
        let shown = super::blocked_runs::attention(&app, &workflow).await;
        assert_eq!((&shown["reason"], &shown["message"]), (&json!("workflow_replay_blocked"), &json!("The activity type must not be empty.")),
            "{route}: {shown}");
    }
}
