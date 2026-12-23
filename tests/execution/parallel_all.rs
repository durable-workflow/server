use super::*;

fn entry(base: i64, size: usize, index: usize, kind: &str) -> Value {
    let prefix = match kind {
        "activity" => "parallel-activities",
        "child" => "parallel-children",
        "timer" => "parallel-timers",
        _ => "parallel-calls",
    };
    json!({"parallel_group_id":format!("{prefix}:{base}:{size}"),"parallel_group_kind":kind,
        "parallel_group_base_sequence":base,"parallel_group_size":size,"parallel_group_index":index})
}

fn with_path(mut command: Value, path: Vec<Value>) -> Value {
    command
        .as_object_mut()
        .unwrap()
        .extend(path.last().unwrap().as_object().unwrap().clone());
    command["parallel_group_path"] = json!(path);
    command
}

fn activity(index: i64) -> Value {
    json!({"type":"schedule_activity","activity_type":"echo_activity",
        "arguments":envelope(Payload::Array(vec![Payload::Long(9007199254740993 + index)]))})
}

fn all_activities(size: usize) -> Value {
    json!(
        (0..size)
            .map(|index| with_path(
                activity(index as i64),
                vec![entry(1, size, index, "activity")]
            ))
            .collect::<Vec<_>>()
    )
}

async fn observe(database: &TestDatabase, app: &Router, run: &Value) -> Value {
    let before = chrono::Utc::now().to_rfc3339();
    let summary = run_observation_active_summaries::observe(app, "default", run).await;
    let after = chrono::Utc::now().to_rfc3339();
    assert_eq!(summary["summary_state"], "observed", "{summary}");
    let mut snapshot = summary.clone();
    snapshot["reference_clock_start"] = json!(before);
    snapshot["reference_clock_end"] = json!(after);
    snapshot["reference_activities"] =
        reference_activities(database, run["run_id"].as_str().unwrap()).await;
    assert_opening_clocks(database, run["run_id"].as_str().unwrap()).await;
    run_observation_summaries::export_reference_for(
        database,
        &snapshot,
        &summary["history"],
        "DW_TEST_PARALLEL_ALL_REFERENCE",
    )
    .await;
    summary
}

async fn assert_opening_clocks(database: &TestDatabase, run: &str) {
    // Compare original stored precision, not the observation wire's seconds dates.
    macro_rules! check {
        ($pool:expr,$query:expr) => {{
            let pool = $pool;
            let wrong: i64 = sqlx::query_scalar($query)
                .bind(run)
                .fetch_one(&pool)
                .await
                .unwrap();
            pool.close().await;
            assert_eq!(
                wrong, 0,
                "retained wait must use its canonical scheduled/started history clock"
            );
        }};
    }
    match database {
        TestDatabase::Sqlite(dir) => check!(
            sqlx::SqlitePool::connect(&format!(
                "sqlite://{}",
                dir.path().join("runtime.sqlite").display()
            ))
            .await
            .unwrap(),
            "SELECT COUNT(*) FROM workflow_run_waits w WHERE w.workflow_run_id=$1 AND w.kind='activity' AND (w.opened_at IS NULL OR w.opened_at IS NOT (SELECT h.recorded_at FROM workflow_history_events h WHERE h.workflow_run_id=w.workflow_run_id AND h.event_type IN ('ActivityScheduled','ActivityStarted') AND json_extract(h.payload,'$.activity_execution_id')=w.resume_source_id ORDER BY h.sequence DESC LIMIT 1))"
        ),
        TestDatabase::Postgres { options, .. } => check!(
            sqlx::postgres::PgPoolOptions::new()
                .connect_with(options.as_ref().clone())
                .await
                .unwrap(),
            "SELECT COUNT(*) FROM workflow_run_waits w WHERE w.workflow_run_id=$1 AND w.kind='activity' AND (w.opened_at IS NULL OR w.opened_at IS DISTINCT FROM (SELECT h.recorded_at FROM workflow_history_events h WHERE h.workflow_run_id=w.workflow_run_id AND h.event_type IN ('ActivityScheduled','ActivityStarted') AND h.payload->>'activity_execution_id'=w.resume_source_id ORDER BY h.sequence DESC LIMIT 1))"
        ),
        TestDatabase::MySql { options, .. } => check!(
            sqlx::mysql::MySqlPoolOptions::new()
                .connect_with(options.as_ref().clone())
                .await
                .unwrap(),
            "SELECT COUNT(*) FROM workflow_run_waits w WHERE w.workflow_run_id=? AND w.kind='activity' AND (w.opened_at IS NULL OR NOT(w.opened_at <=> (SELECT h.recorded_at FROM workflow_history_events h WHERE h.workflow_run_id=w.workflow_run_id AND h.event_type IN ('ActivityScheduled','ActivityStarted') AND JSON_UNQUOTE(JSON_EXTRACT(h.payload,'$.activity_execution_id'))=w.resume_source_id ORDER BY h.sequence DESC LIMIT 1)))"
        ),
    }
}

async fn reference_activities(database: &TestDatabase, run: &str) -> Value {
    const QUERY: &str = "SELECT a.id,a.activity_type,a.status,a.current_attempt_id,CAST(a.retry_policy AS TEXT),CAST(a.schedule_deadline_at AS TEXT),CAST(a.close_deadline_at AS TEXT),CAST(a.heartbeat_deadline_at AS TEXT),CAST(a.schedule_to_close_deadline_at AS TEXT),CAST(p.attempt_number AS TEXT),CAST((SELECT opened_at FROM workflow_run_waits w WHERE w.workflow_run_id=a.workflow_run_id AND w.resume_source_id=a.id AND w.kind='activity') AS TEXT) FROM activity_executions a LEFT JOIN activity_attempts p ON p.id=a.current_attempt_id AND p.activity_execution_id=a.id WHERE a.workflow_run_id=$1 ORDER BY a.sequence,a.id";
    macro_rules! rows {
        ($pool:expr,$query:expr)=>{{
            let pool=$pool;
            let rows:Vec<(String,String,String,Option<String>,Option<String>,Option<String>,Option<String>,Option<String>,Option<String>,Option<String>,Option<String>)>
                =sqlx::query_as($query).bind(run).fetch_all(&pool).await.unwrap();
            pool.close().await;
            rows.into_iter().map(|(id,kind,status,attempt,policy,schedule,close,heartbeat,lifecycle,number,opened)|
                json!({"id":id,"activity_type":kind,"status":status,"current_attempt_id":attempt,
                "retry_policy":policy,"schedule_deadline_at":schedule,"close_deadline_at":close,
                "heartbeat_deadline_at":heartbeat,"schedule_to_close_deadline_at":lifecycle,"attempt_number":number.map(|value|value.parse::<i64>().unwrap()),"reference_opened_at":opened})).collect::<Vec<_>>()
        }};
    }
    json!(match database {
        TestDatabase::Sqlite(dir) => rows!(
            sqlx::SqlitePool::connect(&format!(
                "sqlite://{}",
                dir.path().join("runtime.sqlite").display()
            ))
            .await
            .unwrap(),
            QUERY
        ),
        TestDatabase::Postgres { options, .. } => rows!(
            sqlx::postgres::PgPoolOptions::new()
                .connect_with(options.as_ref().clone())
                .await
                .unwrap(),
            QUERY
        ),
        TestDatabase::MySql { options, .. } => rows!(
            sqlx::mysql::MySqlPoolOptions::new()
                .connect_with(options.as_ref().clone())
                .await
                .unwrap(),
            "SELECT a.id,a.activity_type,a.status,a.current_attempt_id,CAST(a.retry_policy AS CHAR),CAST(a.schedule_deadline_at AS CHAR),CAST(a.close_deadline_at AS CHAR),CAST(a.heartbeat_deadline_at AS CHAR),CAST(a.schedule_to_close_deadline_at AS CHAR),CAST(p.attempt_number AS CHAR),CAST((SELECT opened_at FROM workflow_run_waits w WHERE w.workflow_run_id=a.workflow_run_id AND w.resume_source_id=a.id AND w.kind='activity') AS CHAR) FROM activity_executions a LEFT JOIN activity_attempts p ON p.id=a.current_attempt_id AND p.activity_execution_id=a.id WHERE a.workflow_run_id=? ORDER BY a.sequence,a.id"
        ),
    })
}

async fn complete_activity(app: &Router, task: &Value, value: i64) -> (StatusCode, Value) {
    request(
        app,
        "POST",
        &format!(
            "/api/worker/activity-tasks/{}/complete",
            task["task_id"].as_str().unwrap()
        ),
        json!({"lease_owner":task["lease_owner"],"activity_attempt_id":task["activity_attempt_id"],
            "result":envelope(Payload::Long(value))}),
    )
    .await
}

#[cfg(debug_assertions)]
async fn register_tracked_groups(app: &Router, worker: &str) {
    register_tracked_group_reader(app, worker, true).await;
}

#[cfg(debug_assertions)]
fn tracked_group_registration(worker: &str, reads_group_inputs: bool) -> Value {
    let mut body = json!({
        "worker_id": worker, "task_queue": "test", "runtime": "rust",
        "supported_workflow_types": ["echo"], "supported_activity_types": ["echo_activity"],
        "capabilities": ["cooperative_cancellation","query_tasks"],
        "capability_manifest": {
            "local_activities": {"supported": false, "minimum_protocol_version": "1.18"},
            "worker_sessions": {"supported": false, "minimum_protocol_version": "1.18"},
            "sticky_execution": {"supported": false, "minimum_protocol_version": "1.18"},
            "workflow_task_turns": {"supported": true, "minimum_protocol_version": "1.24"},
        },
    });
    if reads_group_inputs {
        body["capability_manifest"]["grouped_workflow_turn_inputs"] =
            json!({"supported":true,"minimum_protocol_version":"1.24"});
    }
    body
}

#[cfg(debug_assertions)]
async fn register_tracked_group_reader(app: &Router, worker: &str, reads_group_inputs: bool) {
    let (status, response) = request_protocol(app, "POST", "/api/worker/register",
        tracked_group_registration(worker, reads_group_inputs), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{} {}", response["reason"], response["errors"]);
    assert_eq!(response["protocol_version"], "1.24");
    assert_eq!(response["server_capabilities"]["grouped_workflow_turn_inputs"]["supported"] == true, reads_group_inputs);
}

#[cfg(debug_assertions)]
async fn claim_tracked_group(app: &Router, worker: &str, request_id: &str, timeout_seconds: u64) -> Value {
    let (status, response) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll", json!({
        "worker_id": worker, "task_queue": "test", "timeout_seconds": timeout_seconds,
        "poll_request_id": request_id,
    }), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    response["task"].clone()
}

#[cfg(debug_assertions)]
async fn complete_tracked_group(app: &Router, task: &Value, commands: Value) {
    let id = task["task_id"].as_str().unwrap();
    let (status, response) = request_protocol(
        app, "POST", &format!("/api/worker/workflow-tasks/{id}/complete"),
        completion(task, commands), "1.24",
    ).await;
    assert_eq!(status, StatusCode::OK, "{response}");
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn coalesced_activity_groups_keep_both_applications_in_one_turn() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_group_input_rollout();
    let app = router(runtime.clone());
    let worker = "tracked-groups";
    let older_reader = "tracked-before-group-inputs";
    register_tracked_groups(&app, worker).await;
    register_tracked_group_reader(&app, older_reader, false).await;
    let run = start(&app, "tracked-groups").await;

    let initial = claim_tracked_group(&app, worker, "initial", 0).await;
    let commands: Vec<_> = [1, 3].into_iter().flat_map(|base| {
        (0..2).map(move |index| with_path(activity(base + index as i64), vec![
            entry(base, 2, index, "activity"),
        ]))
    }).collect();
    complete_tracked_group(&app, &initial, json!(commands)).await;

    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let mut activity_ids: Vec<_> = history.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "ActivityScheduled")
        .map(|event| (event["payload"]["sequence"].as_i64().unwrap(), &event["payload"]["activity_execution_id"]))
        .collect();
    activity_ids.sort_by_key(|(sequence, _)| *sequence);
    assert_eq!(activity_ids.len(), 4);
    let mut tasks = Vec::new();
    for _ in 0..4 {
        tasks.push(poll(&app, worker, "activity").await);
    }
    for (sequence, id) in &activity_ids {
        let task = tasks.iter().find(|task| task["activity_execution_id"] == **id).unwrap();
        assert_eq!(complete_activity(&app, task, *sequence).await.0, StatusCode::OK);
    }

    let export_path = format!("/api/workflows/tracked-groups/runs/{}/history/export?schema_version=3", run["run_id"].as_str().unwrap());
    let export = async |app: &Router| {
        let (status, bundle) = request(app, "GET", &export_path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{bundle}");
        bundle
    };
    let import = async |app: &Router, bundle: &Value, dry_run: bool| {
        request(app, "POST", "/api/workflows/import/history", json!({"bundle":bundle,"dry_run":dry_run})).await
    };
    let ready = export(&app).await;
    assert!(claim_tracked_group(&app, older_reader, "before-group-claim", 0).await.is_null());
    let ordinary = start(&app, "ordinary-for-older-reader").await;
    let ordinary_claim = claim_tracked_group(&app, older_reader, "ordinary", 0).await;
    assert_eq!(ordinary_claim["workflow_run_id"], ordinary["run_id"]);
    assert_eq!(ordinary_claim["workflow_task_turn"]["turn_sequence"], 1);
    let ordinary_commands = json!([{"type":"complete_workflow","result":envelope(Payload::Boolean(true))}]);
    let mut ordinary_completion = completion(&ordinary_claim, ordinary_commands);
    ordinary_completion["workflow_poll"] = json!({
        "worker_id":older_reader,"task_queue":"test","poll_request_id":"older-carried","timeout_seconds":0
    });
    let (status, answer) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/complete", ordinary_claim["task_id"].as_str().unwrap()),
        ordinary_completion, "1.24").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["workflow_poll"], json!({"leased":false}), "{answer}");
    let successor = claim_tracked_group(&app, worker, "coalesced", 0).await;
    assert_eq!(successor["workflow_task_turn"]["turn_sequence"], 2);
    assert_eq!(successor, claim_tracked_group(&app, worker, "coalesced", 0).await);
    let outcomes: Vec<_> = activity_ids.iter().skip(1).step_by(2).map(|(_, id)| {
        let event = successor["history_events"].as_array().unwrap().iter()
            .find(|event| event["event_type"] == "ActivityCompleted"
                && event["payload"]["activity_execution_id"] == **id).unwrap();
        json!({"history_sequence":event["sequence"], "turn_sequence":2})
    }).collect();
    assert_eq!(successor["workflow_task_pending_group_inputs"], json!(outcomes));
    assert_eq!(successor["workflow_task_turn_inputs"], json!([]));
    assert_eq!(ready["workflow_task_group_wakes"], json!([{
        "workflow_task_id": successor["task_id"],
        "history_sequences": outcomes.iter().map(|outcome| &outcome["history_sequence"]).collect::<Vec<_>>(),
    }]));
    assert!(ready["tasks"].as_array().unwrap().iter().all(|task| {
        task["payload"].get("_server_workflow_group_wake_inputs").is_none()
    }));

    let closed_database = TestDatabase::new().await;
    let closed_runtime = closed_database.open().await.unwrap();
    let stable = router(closed_runtime.clone().with_workflow_turn_replay());
    let enabled = router(closed_runtime.clone().with_group_input_rollout());
    let requirement = "grouped_workflow_turn_inputs_required";
    let without_requirement = |mut bundle: Value| {
        for event in bundle["history_events"].as_array_mut().unwrap() {
            if let Some(payload) = event["payload"].as_object_mut() {
                payload.remove(requirement);
            }
        }
        workflow_import_fences::with_integrity(&mut bundle);
        bundle
    };
    let unmarked = without_requirement(ready.clone());
    for importing in [&stable, &enabled] {
        let (status, report) = import(importing, &unmarked, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        workflow_import_fences::refused(&report, "turns.invalid_group_wake", "pending group wake");
    }
    let events = ready["history_events"].as_array().unwrap();
    let later_schedule = events.iter().enumerate()
        .filter(|(_, event)| event["type"] == "ActivityScheduled").nth(1).unwrap().0;
    for mut invalid in [unmarked, ready.clone()] {
        invalid["history_events"][later_schedule]["payload"][requirement] = json!(true);
        workflow_import_fences::with_integrity(&mut invalid);
        let (status, report) = import(&enabled, &invalid, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        workflow_import_fences::refused(&report, "turns.group_input_authoring_unavailable", "first supported grouped schedule");
    }

    let target_database = TestDatabase::new().await;
    let target_runtime = target_database.open().await.unwrap().with_workflow_turn_replay();
    let target = router(target_runtime.clone());
    let earlier_member = &ready["history_events"].as_array().unwrap().iter().find(|event| {
        event["type"] == "ActivityCompleted" && event["payload"]["activity_execution_id"] == *activity_ids[0].1
    }).unwrap()["sequence"];
    let mut invalid_ready = ready.clone();
    invalid_ready["workflow_task_group_wakes"][0]["history_sequences"][0] = earlier_member.clone();
    workflow_import_fences::with_integrity(&mut invalid_ready);
    let (status, report) = import(&target, &invalid_ready, true).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    workflow_import_fences::refused(&report, "turns.invalid_group_wake", "closing outcome");
    let (status, report) = import(&target, &ready, false).await;
    assert_eq!(status, StatusCode::CREATED, "{report}");
    register_tracked_groups(&target, worker).await;
    register_tracked_group_reader(&target, older_reader, false).await;
    assert!(claim_tracked_group(&target, older_reader, "older-after-import", 0).await.is_null());
    let imported = claim_tracked_group(&target, worker, "imported-wake", 0).await;
    assert_eq!(imported["task_id"], successor["task_id"]);
    assert_eq!(imported["workflow_task_pending_group_inputs"], json!(outcomes));
    let finish = || json!([{"type":"complete_workflow","result":envelope(Payload::Boolean(true))}]);
    complete_tracked_group(&target, &imported, finish()).await;
    let imported_export = export(&target).await;
    assert_eq!(imported_export["workflow_task_turn_inputs"], json!(outcomes));
    assert!(imported_export.get("workflow_task_group_wakes").is_none());

    let id = successor["task_id"].as_str().unwrap();
    let checkpoint_path = format!("/api/worker/workflow-tasks/{id}/cancellation-scopes/checkpoint");
    let mut checkpoint = completion(&successor, json!([
        {"type":"record_version_marker","change_id":"after-groups","version":1,
            "min_supported":1,"max_supported":1},
    ]));
    checkpoint["checkpoint_id"] = json!("after-groups");
    checkpoint["start_sequence"] = json!(5);
    let (status, retained) = request_protocol(&app, "POST", &checkpoint_path, checkpoint.clone(), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{}", retained["reason"]);
    assert_eq!(retained["checkpointed"], true);
    let (status, retry) = request_protocol(&app, "POST", &checkpoint_path, checkpoint, "1.24").await;
    assert_eq!(status, StatusCode::OK, "{}", retry["reason"]);
    assert_eq!(retry["duplicate"], true);
    assert_eq!(retry["history_refresh_page_token"], retained["history_refresh_page_token"]);
    let (status, refreshed) = request_protocol(
        &app, "POST", &format!("/api/worker/workflow-tasks/{id}/history"),
        json!({"lease_owner":worker, "workflow_task_attempt":successor["workflow_task_attempt"],
            "next_history_page_token":retained["history_refresh_page_token"]}),
        "1.24",
    ).await;
    assert_eq!(status, StatusCode::OK, "{}", refreshed["reason"]);
    assert_eq!(refreshed["workflow_task_turn_inputs"], json!(outcomes));
    assert_eq!(refreshed["workflow_task_turns"].as_array().unwrap().last(), Some(&successor["workflow_task_turn"]));

    let (status, failed) = request_protocol(
        &app, "POST", &format!("/api/worker/workflow-tasks/{id}/fail"),
        json!({"lease_owner":worker,"workflow_task_attempt":successor["workflow_task_attempt"],
            "failure":{"type":"RuntimeException","message":"replace the checkpointing worker"}}),
        "1.24",
    ).await;
    assert_eq!(status, StatusCode::OK, "{}", failed["reason"]);
    assert!(claim_tracked_group(&app, older_reader, "after-group-application", 0).await.is_null());
    let replacement = claim_tracked_group(&app, worker, "replacement", 2).await;
    assert_eq!(replacement["task_id"], failed["next_task_id"]);
    assert_eq!(replacement["task_id"], successor["task_id"]);
    assert_eq!(replacement["workflow_task_turn"], successor["workflow_task_turn"]);
    assert_eq!(replacement["workflow_task_turn_inputs"], json!(outcomes));
    assert!(replacement.get("workflow_task_pending_group_inputs").is_none());
    complete_tracked_group(&app, &replacement, finish()).await;
    assert!(claim_tracked_group(&app, worker, "after-completion", 0).await.is_null());
    let finished = export(&app).await;
    assert_eq!(finished["workflow_task_turn_inputs"], json!(outcomes));
    let query_app = app.clone();
    let waiting_query = tokio::spawn(async move {
        request(&query_app, "POST", "/api/workflows/tracked-groups/query/state", json!({"input":[1]})).await
    });
    let query_poll = async |worker_id| {
        let (status, body) = request_protocol(&app, "POST", "/api/worker/query-tasks/poll", json!({
            "worker_id":worker_id,"task_queue":"test","timeout_seconds":1
        }), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["task"].clone()
    };
    assert!(query_poll(older_reader).await.is_null());
    let query = query_poll(worker).await;
    assert_eq!(query["run_id"], run["run_id"], "{query}");
    assert_eq!(query["workflow_task_turn_inputs"], json!(outcomes));
    let (status, answered) = request_protocol(&app, "POST",
        &format!("/api/worker/query-tasks/{}/complete", query["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":query["lease_owner"],"query_task_attempt":query["query_task_attempt"],
            "result_envelope":envelope(Payload::Boolean(true))}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    let (status, answer) = waiting_query.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");
    let unmarked = without_requirement(finished.clone());
    for importing in [&stable, &enabled] {
        let (status, report) = import(importing, &unmarked, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        workflow_import_fences::refused(&report, "turns.invalid_input_reference", "committed input");
    }
    let closed = router(closed_runtime.clone().with_workflow_turn_rollout());
    let mut invalid_finished = finished.clone();
    invalid_finished["workflow_task_turn_inputs"][0]["history_sequence"] = earlier_member.clone();
    workflow_import_fences::with_integrity(&mut invalid_finished);
    let (status, report) = import(&closed, &invalid_finished, true).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    workflow_import_fences::refused(&report, "turns.invalid_input_reference", "committed input");
    let (status, report) = import(&closed, &finished, false).await;
    assert_eq!(status, StatusCode::CREATED, "{report}");
    let reopened_export = export(&closed).await;
    assert_eq!(reopened_export["workflow_task_turns"], finished["workflow_task_turns"]);
    assert_eq!(reopened_export["workflow_task_turn_inputs"], finished["workflow_task_turn_inputs"]);
    target_runtime.close().await;
    target_database.remove().await;
    closed_runtime.close().await;
    closed_database.remove().await;
    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn group_authoring_seals_reader_requirement_before_wake_and_survives_reopen() {
    let database = TestDatabase::new().await;
    let writer = database.open().await.unwrap().with_group_input_rollout();
    let app = router(writer.clone());
    let reader = "group-capable-reader";
    let older = "tracked-before-group-authoring";
    register_tracked_groups(&app, reader).await;
    register_tracked_group_reader(&app, older, false).await;
    let run = start(&app, "group-authoring").await;
    let initial = claim_tracked_group(&app, reader, "initial", 0).await;
    complete_tracked_group(&app, &initial, all_activities(2)).await;
    let export = format!("/api/workflows/group-authoring/runs/{}/history/export?schema_version=3",
        run["run_id"].as_str().unwrap());
    let (status, scheduled) = request(&app, "GET", &export, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{scheduled}");
    let history = scheduled["history_events"].as_array().unwrap();
    let authored: Vec<_> = history.iter().filter(|event| event["type"] == "ActivityScheduled"
        && event["payload"]["grouped_workflow_turn_inputs_required"] == true)
        .map(|event| event["sequence"].as_i64().unwrap()).collect();
    assert_eq!(authored.len(), 1);
    let first_requirement = "SELECT first_history_sequence FROM dw_group_input_requirements";
    assert_eq!(task_retry::rows(&database, first_requirement).await, authored[0]);
    assert_eq!(scheduled["workflow_task_turn_inputs"], json!([]));
    assert!(scheduled.get("workflow_task_group_wakes").is_none());
    drop(app);
    writer.close().await;

    let replay = database.open().await.unwrap().with_workflow_turn_replay();
    let app = router(replay.clone());
    let target_db = TestDatabase::new().await;
    let target_runtime = target_db.open().await.unwrap().with_workflow_turn_replay();
    let target = router(target_runtime.clone());
    let (status, restored) = request(&target, "POST", "/api/workflows/import/history",
        json!({"bundle":scheduled})).await;
    assert_eq!(status, StatusCode::CREATED, "{restored}");
    assert_eq!(task_retry::rows(&target_db, first_requirement).await, authored[0]);
    register_tracked_groups(&target, reader).await;
    register_tracked_group_reader(&target, older, false).await;
    let query_app = target.clone();
    let pending_query = tokio::spawn(async move {
        request(&query_app, "POST", "/api/workflows/group-authoring/query/state", json!({"input":[1]})).await
    });
    let query_poll = async |worker| {
        let (status, answer) = request_protocol(&target, "POST", "/api/worker/query-tasks/poll", json!({
            "worker_id":worker,"task_queue":"test","timeout_seconds":1
        }), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer["task"].clone()
    };
    assert!(query_poll(older).await.is_null());
    let query = query_poll(reader).await;
    assert_eq!(query["run_id"], run["run_id"], "{query}");
    assert_eq!(query["workflow_task_turn_inputs"], json!([]));
    let (status, answered) = request_protocol(&target, "POST",
        &format!("/api/worker/query-tasks/{}/complete", query["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":query["lease_owner"],"query_task_attempt":query["query_task_attempt"],
            "result_envelope":envelope(Payload::Boolean(true))}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    assert_eq!(pending_query.await.unwrap().0, StatusCode::OK);
    drop(target);
    target_runtime.close().await;
    target_db.remove().await;

    for value in 0..2 {
        let activity = poll(&app, reader, "activity").await;
        assert_eq!(complete_activity(&app, &activity, value).await.0, StatusCode::OK);
    }
    assert!(claim_tracked_group(&app, older, "after-activity-group", 0).await.is_null());
    let successor = claim_tracked_group(&app, reader, "group-resume", 0).await;
    assert_eq!(successor["run_id"], run["run_id"]);
    let inputs = successor["workflow_task_pending_group_inputs"].clone();
    assert_eq!(inputs.as_array().unwrap().len(), 1, "{successor}");
    complete_tracked_group(&app, &successor, json!([{"type":"complete_workflow",
        "result":envelope(Payload::Boolean(true))}])).await;
    let (status, closed) = request(&app, "GET", &export, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["workflow_task_turn_inputs"], inputs);
    drop(app);
    replay.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn grouped_rollout_grants_authoring_to_capable_claims_without_enrolling_legacy_groups() {
    let database = TestDatabase::new().await;
    let writer = database.open().await.unwrap().with_group_input_rollout();
    let app = router(writer.clone());
    let capable = "group-authoring-reader";
    let older = "older-tracked-reader";
    register_tracked_groups(&app, capable).await;
    register_tracked_group_reader(&app, older, false).await;

    let legacy = start(&app, "already-legacy-group").await;
    let first = claim_tracked_group(&app, older, "legacy-first", 0).await;
    assert_eq!(first["run_id"], legacy["run_id"]);
    assert_eq!(first["workflow_task_turn"]["turn_sequence"], 1);
    complete_tracked_group(&app, &first, all_activities(2)).await;
    for result in 0..2 {
        let task = poll(&app, capable, "activity").await;
        assert_eq!(complete_activity(&app, &task, result).await.0, StatusCode::OK);
    }
    let second = claim_tracked_group(&app, capable, "legacy-second", 0).await;
    assert!(second.get("workflow_task_pending_group_inputs").is_none());
    let next_group: Vec<_> = (0..2).map(|index|
        with_path(activity(3 + index as i64), vec![entry(3, 2, index, "activity")])
    ).collect();
    complete_tracked_group(&app, &second, json!(next_group)).await;
    for result in 0..2 {
        let task = poll(&app, capable, "activity").await;
        assert_eq!(complete_activity(&app, &task, result).await.0, StatusCode::OK);
    }
    let third = claim_tracked_group(&app, older, "legacy-third", 0).await;
    assert_eq!(third["run_id"], legacy["run_id"]);
    assert!(third.get("workflow_task_pending_group_inputs").is_none());
    let done = || json!([{"type":"complete_workflow","result":envelope(Payload::Boolean(true))}]);
    complete_tracked_group(&app, &third, done()).await;
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM dw_group_input_requirements").await, 0);

    let enrolled = start(&app, "capable-first-group").await;
    let first = claim_tracked_group(&app, capable, "new-first", 0).await;
    assert_eq!(first["run_id"], enrolled["run_id"]);
    complete_tracked_group(&app, &first, all_activities(2)).await;
    let history = run_history(&app, &enrolled["workflow_id"], &enrolled["run_id"]).await;
    assert_eq!(history.as_array().unwrap().iter().filter(|event|
        event["payload"]["grouped_workflow_turn_inputs_required"] == true).count(), 1);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM dw_group_input_requirements").await, 1);
    drop(app);
    writer.close().await;

    let replay = database.open().await.unwrap().with_workflow_turn_replay();
    let app = router(replay.clone());
    for result in 0..2 {
        let task = poll(&app, capable, "activity").await;
        assert_eq!(complete_activity(&app, &task, result).await.0, StatusCode::OK);
    }
    assert!(claim_tracked_group(&app, older, "cannot-take-marked", 0).await.is_null());
    let successor = claim_tracked_group(&app, capable, "marked-resume", 0).await;
    assert_eq!(successor["run_id"], enrolled["run_id"]);
    assert_eq!(successor["workflow_task_pending_group_inputs"].as_array().unwrap().len(), 1);
    complete_tracked_group(&app, &successor, done()).await;
    drop(app);
    replay.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn grouped_outcome_history_routes_update_validation_to_a_group_reader() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_group_input_rollout();
    let app = router(runtime.clone());
    let reader = "group-validator";
    let older = "tracked-validator";
    let register = async |worker, reads_group_inputs| {
        let mut registration = tracked_group_registration(worker, reads_group_inputs);
        registration["capabilities"] = json!(["workflow_updates","update_validation_tasks"]);
        registration["workflow_command_contracts"]["echo"] = json!({
            "signals":["finish"],"queries":[],"updates":["check"],"update_validators":["check"],
            "update_contracts":[{"name":"check","parameters":[{"name":"value","type":"int",
                "required":true,"variadic":false,"default_available":false,"allows_null":false}]}]
        });
        let (status, body) = request_protocol(&app, "POST", "/api/worker/register", registration, "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body
    };
    let registration = register(reader, true).await;
    register(older, false).await;
    let run = start(&app, "grouped-validation").await;
    let initial = claim_tracked_group(&app, reader, "initial", 0).await;
    complete_tracked_group(&app, &initial, all_activities(2)).await;
    for value in 0..2 {
        let activity = poll(&app, reader, "activity").await;
        assert_eq!(complete_activity(&app, &activity, value).await.0, StatusCode::OK);
    }
    let older_skips_validation = async || {
        let (status, skipped) = request(&app, "POST", "/api/worker/update-validation-tasks/poll",
            json!({"worker_id":older,"task_queue":"test","timeout_seconds":1})).await;
        assert_eq!(status, StatusCode::OK, "{skipped}");
        assert!(skipped["task"].is_null(), "{skipped}");
    };
    let before_application = update_validation::send_update(&app, "grouped-validation", "check",
        update_validation::update_body(6, Some("before-group-application")));
    older_skips_validation().await;
    let validator = update_validation::poll_validation(&app, reader, "test").await;
    assert_eq!(validator["run_id"], run["run_id"], "{validator}");
    assert_eq!(validator["workflow_task_turn_inputs"], json!([]));
    let (status, verdict) = update_validation::complete(
        &app, validator["update_validation_task_id"].as_str().unwrap(), "reject",
        json!({"lease_owner":reader,"update_validation_attempt":validator["update_validation_attempt"],
            "registration_token":registration["registration_token"],
            "failure":{"message":"qualification only"}}),
    ).await;
    assert_eq!(status, StatusCode::OK, "{verdict}");
    assert_eq!(before_application.await.unwrap().0, StatusCode::UNPROCESSABLE_ENTITY);
    let successor = claim_tracked_group(&app, reader, "group-successor", 0).await;
    let application = &successor["workflow_task_pending_group_inputs"];
    assert_eq!(application.as_array().unwrap().len(), 1, "{successor}");
    complete_tracked_group(&app, &successor, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;

    let pending = update_validation::send_update(&app, "grouped-validation", "check",
        update_validation::update_body(7, Some("grouped-validator")));
    older_skips_validation().await;
    let validator = update_validation::poll_validation(&app, reader, "test").await;
    assert_eq!(validator["run_id"], run["run_id"], "{validator}");
    assert_eq!(validator["workflow_task_turn_inputs"], *application);
    let (status, verdict) = update_validation::complete(
        &app, validator["update_validation_task_id"].as_str().unwrap(), "approve",
        json!({"lease_owner":reader,"update_validation_attempt":validator["update_validation_attempt"],
            "registration_token":registration["registration_token"]}),
    ).await;
    assert_eq!(status, StatusCode::OK, "{verdict}");
    let (status, admitted) = pending.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{admitted}");
    drop(app);
    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn fail_fast_activity_group_applies_only_the_first_terminal_failure() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_group_inputs();
    let app = router(runtime.clone());
    let worker = "fail-fast-groups";
    register_tracked_groups(&app, worker).await;
    let run = start(&app, "fail-fast-groups").await;

    let initial = claim_tracked_group(&app, worker, "initial", 0).await;
    let mut commands = all_activities(2);
    for command in commands.as_array_mut().unwrap() {
        command["retry_policy"] = json!({"max_attempts": 2, "backoff_seconds": [0]});
    }
    complete_tracked_group(&app, &initial, commands).await;

    let first = poll(&app, worker, "activity").await;
    let sibling = poll(&app, worker, "activity").await;
    let fail = async |task: &Value, non_retryable| {
        let id = task["task_id"].as_str().unwrap();
        let (status, response) = request(&app, "POST", &format!("/api/worker/activity-tasks/{id}/fail"), json!({
            "lease_owner":task["lease_owner"], "activity_attempt_id":task["activity_attempt_id"],
            "failure":{"type":"RuntimeException", "message":"group member failed", "non_retryable":non_retryable},
        })).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["recorded"], true);
        response["next_task_id"].clone()
    };

    let retry_id = fail(&first, false).await;
    assert!(retry_id.is_string());
    assert!(claim_tracked_group(&app, worker, "while-retrying", 0).await.is_null());
    let retry = poll_with_timeout(&app, worker, "activity", 5).await;
    assert_eq!(retry["task_id"], retry_id);
    assert_eq!(retry["activity_execution_id"], first["activity_execution_id"]);
    assert_eq!(retry["attempt_number"], 2);
    let resumed_id = fail(&retry, false).await;
    assert!(resumed_id.is_string());
    assert_eq!(fail(&sibling, true).await, resumed_id);

    assert_fail_fast_group_round_trip(&app, &run, worker, "ActivityFailed", [&first, &retry, &sibling], Some(&resumed_id)).await;
    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn fail_fast_activity_group_applies_only_the_first_terminal_timeout() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_group_inputs();
    let app = router(runtime.clone());
    let worker = "timeout-groups";
    register_tracked_groups(&app, worker).await;
    let run = start(&app, "timeout-groups").await;

    let initial = claim_tracked_group(&app, worker, "initial", 0).await;
    let mut commands = all_activities(2);
    commands[0]["retry_policy"] = json!({"max_attempts": 2, "backoff_seconds": [0]});
    commands[1]["retry_policy"] = json!({"max_attempts": 1});
    for command in commands.as_array_mut().unwrap() {
        command["start_to_close_timeout"] = json!(300);
    }
    complete_tracked_group(&app, &initial, commands).await;

    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let retrying_member = &history.as_array().unwrap().iter().find(|event| {
        event["event_type"] == "ActivityScheduled" && event["payload"]["sequence"] == 1
    }).unwrap()["payload"]["activity_execution_id"];
    let mut first = poll(&app, worker, "activity").await;
    let mut sibling = poll(&app, worker, "activity").await;
    if first["activity_execution_id"] != *retrying_member {
        std::mem::swap(&mut first, &mut sibling);
    }
    assert_eq!(first["activity_execution_id"], *retrying_member);
    assert!(sibling.is_object());

    let expire = async |task: &Value, expected_event: &str| {
        let affected = database.forge(
            "UPDATE activity_executions SET close_deadline_at='2020-01-02 03:04:05' WHERE id=$1",
            &[task["activity_execution_id"].as_str().unwrap()],
        ).await;
        assert_eq!(affected, 1);
        let deadline = tokio::time::Instant::now() + TIMER_FIRE_BOUND;
        loop {
            let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
            if history.as_array().unwrap().iter().any(|event| {
                event["event_type"] == expected_event
                    && event["payload"]["activity_attempt_id"] == task["activity_attempt_id"]
            }) {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "missing {expected_event}: {history}");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    };
    expire(&first, "ActivityRetryScheduled").await;
    assert!(claim_tracked_group(&app, worker, "while-retrying", 0).await.is_null());
    let retry = poll_with_timeout(&app, worker, "activity", 5).await;
    assert_eq!(retry["activity_execution_id"], first["activity_execution_id"]);
    assert_eq!(retry["attempt_number"], 2);
    expire(&retry, "ActivityTimedOut").await;
    expire(&sibling, "ActivityTimedOut").await;

    assert_fail_fast_group_round_trip(&app, &run, worker, "ActivityTimedOut", [&first, &retry, &sibling], None).await;
    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
async fn assert_fail_fast_group_round_trip(
    app: &Router,
    run: &Value,
    worker: &str,
    terminal_event: &str,
    [first, retry, sibling]: [&Value; 3],
    expected_resume: Option<&Value>,
) {
    let export_path = format!(
        "/api/workflows/{}/runs/{}/history/export?schema_version=3",
        run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap(),
    );
    let export = async |app: &Router| {
        let (status, bundle) = request(app, "GET", &export_path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{bundle}");
        bundle
    };
    let import = async |app: &Router, bundle: &Value, dry_run: bool| {
        request(app, "POST", "/api/workflows/import/history", json!({"bundle":bundle, "dry_run":dry_run})).await
    };
    let ready = export(app).await;
    let ready_tasks: Vec<_> = ready["tasks"].as_array().unwrap().iter()
        .filter(|task| task["type"] == "workflow" && task["status"] == "ready").collect();
    let [ready_task] = ready_tasks.as_slice() else { panic!("expected one ready workflow task: {ready}"); };
    let resumed_id = &ready_task["id"];
    if let Some(expected) = expected_resume {
        assert_eq!(resumed_id, expected);
    }
    let activities = ready["history_events"].as_array().unwrap();
    let position = |kind: &str, task: &Value| activities.iter().find(|event| {
        event["type"] == kind && event["payload"]["activity_attempt_id"] == task["activity_attempt_id"]
    }).unwrap()["sequence"].as_i64().unwrap();
    let retried = position("ActivityRetryScheduled", first);
    let terminal = position(terminal_event, retry);
    let late = position(terminal_event, sibling);
    assert!(retried < terminal && terminal < late);
    assert_eq!(ready["workflow_task_turn_inputs"], json!([]));
    assert_eq!(ready["workflow_task_group_wakes"], json!([{
        "workflow_task_id":resumed_id, "history_sequences":[terminal],
    }]));

    let restored_database = TestDatabase::new().await;
    let restored_runtime = restored_database.open().await.unwrap().with_workflow_group_inputs();
    let restored = router(restored_runtime.clone());
    for sequence in [retried, late] {
        let mut invalid = ready.clone();
        invalid["workflow_task_group_wakes"][0]["history_sequences"][0] = json!(sequence);
        workflow_import_fences::with_integrity(&mut invalid);
        let (status, report) = import(&restored, &invalid, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        workflow_import_fences::refused(&report, "turns.invalid_group_wake", "closing outcome");
    }
    let (status, report) = import(&restored, &ready, false).await;
    assert_eq!(status, StatusCode::CREATED, "{report}");
    register_tracked_groups(&restored, worker).await;
    let application = json!([{"history_sequence":terminal, "turn_sequence":2}]);
    for app in [app, &restored] {
        let claimed = claim_tracked_group(app, worker, "first-terminal-outcome", 0).await;
        assert_eq!(&claimed["task_id"], resumed_id);
        assert_eq!(claimed["workflow_task_turn"]["turn_sequence"], 2);
        assert_eq!(claimed["workflow_task_pending_group_inputs"], application);
        assert_eq!(claimed["workflow_task_turn_inputs"], json!([]));
        complete_tracked_group(app, &claimed, json!([{
            "type":"complete_workflow", "result":envelope(Payload::Boolean(true)),
        }])).await;
        let closed = export(app).await;
        assert_eq!(closed["workflow_task_turn_inputs"], application);
        assert!(closed.get("workflow_task_group_wakes").is_none());
    }

    let closed = export(app).await;
    let closed_database = TestDatabase::new().await;
    let closed_runtime = closed_database.open().await.unwrap().with_workflow_group_inputs();
    let imported = router(closed_runtime.clone());
    let (status, report) = import(&imported, &closed, false).await;
    assert_eq!(status, StatusCode::CREATED, "{report}");
    assert_eq!(export(&imported).await["workflow_task_turn_inputs"], application);

    closed_runtime.close().await;
    closed_database.remove().await;
    restored_runtime.close().await;
    restored_database.remove().await;
}

#[cfg(debug_assertions)]
fn cancellation_fixture_groups(children: [&str; 2]) -> Value {
    let mut commands = all_activities(2).as_array().unwrap().clone();
    commands.extend(children.iter().enumerate().map(|(index, id)| with_path(
        json!({"type":"start_child_workflow", "workflow_type":"child", "queue":"children",
            "workflow_id":id, "arguments":envelope(Payload::Array(vec![]))}),
        vec![entry(3, 2, index, "child")],
    )));
    json!(commands)
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn coalesced_child_cancellation_survives_carried_claim_retry_and_import() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_group_inputs();
    let app = router(runtime.clone());
    let worker = "tracked-cancellation";
    register_tracked_groups(&app, worker).await;
    let run = start(&app, "tracked-cancellation").await;
    let initial = claim_tracked_group(&app, worker, "initial", 0).await;

    let children = ["first-cancelled-child", "later-cancelled-child"];
    complete_tracked_group(&app, &initial, cancellation_fixture_groups(children)).await;
    let first = poll(&app, worker, "activity").await;
    let last = poll(&app, worker, "activity").await;
    let (status, earlier) = complete_activity(&app, &first, 1).await;
    assert_eq!((status, &earlier["next_task_id"]), (StatusCode::OK, &Value::Null));
    let (status, closed) = complete_activity(&app, &last, 2).await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    let wake_id = closed["next_task_id"].as_str().unwrap();

    for id in children {
        let (status, response) = request(&app, "POST", &format!("/api/workflows/{id}/cancel"),
            json!({"reason":"terminal child cancellation fixture"})).await;
        assert!(status.is_success(), "{response}");
    }

    let history_path = format!("/api/workflows/tracked-cancellation/runs/{}/history/export?schema_version=3", run["run_id"].as_str().unwrap());
    let export = async |app: &Router| {
        let (status, bundle) = request(app, "GET", &history_path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{bundle}");
        bundle
    };
    let ready = export(&app).await;
    let events = ready["history_events"].as_array().unwrap();
    let completed = &events.iter().find(|event| {
        event["type"] == "ActivityCompleted" && event["payload"]["activity_execution_id"] == last["activity_execution_id"]
    }).unwrap()["sequence"];
    let cancelled: Vec<_> = events.iter().filter(|event| event["type"] == "ChildRunCancelled").collect();
    let [first_cancel, later_cancel] = cancelled.as_slice() else { panic!("expected two child cancellations: {ready}"); };
    assert_eq!(first_cancel["payload"]["sequence"], 3);
    assert_eq!(later_cancel["payload"]["sequence"], 4);
    let cancellation = &first_cancel["sequence"];
    let late = &later_cancel["sequence"];
    assert_eq!(ready["workflow_task_turn_inputs"], json!([]));
    assert_eq!(ready["workflow_task_group_wakes"], json!([{
        "workflow_task_id":wake_id, "history_sequences":[completed, cancellation],
    }]));
    let applications = json!([
        {"history_sequence":completed,"turn_sequence":2},
        {"history_sequence":cancellation,"turn_sequence":2},
    ]);

    let child_bundles = [
        (children[0], &first_cancel["payload"]["child_workflow_run_id"]),
        (children[1], &later_cancel["payload"]["child_workflow_run_id"]),
    ];
    let mut child_exports = Vec::new();
    for (id, child_run) in child_bundles {
        let path = format!("/api/workflows/{id}/runs/{}/history/export?schema_version=3", child_run.as_str().unwrap());
        let (status, bundle) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{bundle}");
        child_exports.push(bundle);
    }
    let import = async |app: &Router, bundle: &Value, dry_run: bool| {
        request(app, "POST", "/api/workflows/import/history", json!({"bundle":bundle,"dry_run":dry_run})).await
    };

    let pending_db = TestDatabase::new().await;
    let pending_runtime = pending_db.open().await.unwrap().with_workflow_group_inputs();
    let pending = router(pending_runtime.clone());
    for bundle in &child_exports {
        let (status, response) = import(&pending, bundle, false).await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
    }
    let mut substituted = ready.clone();
    substituted["workflow_task_group_wakes"][0]["history_sequences"][1] = late.clone();
    workflow_import_fences::with_integrity(&mut substituted);
    let (status, response) = import(&pending, &substituted, true).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    workflow_import_fences::refused(&response, "turns.invalid_group_wake", "closing outcome");
    let (status, response) = import(&pending, &ready, false).await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    register_tracked_groups(&pending, worker).await;
    let imported = claim_tracked_group(&pending, worker, "imported", 0).await;
    assert_eq!(imported["task_id"], wake_id);
    assert_eq!(imported["workflow_task_pending_group_inputs"], applications);

    let (status, response) = request(&app, "POST", "/api/activities", json!({
        "activity_id":"group-cancellation-carrier","activity_type":"echo_activity","task_queue":"test",
        "input":envelope(Payload::Array(vec![])),
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    let carrier = poll(&app, worker, "activity").await;
    let (status, response) = request_protocol(
        &app, "POST", &format!("/api/worker/activity-tasks/{}/complete", carrier["task_id"].as_str().unwrap()),
        json!({"lease_owner":worker,"activity_attempt_id":carrier["activity_attempt_id"],"result":envelope(Payload::Null),
            "workflow_poll":{"worker_id":worker,"task_queue":"test","timeout_seconds":0,"poll_request_id":"carried-group-cancellation"}}), "1.24",
    ).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["workflow_poll"]["leased"], true, "{response}");
    let carried = &response["workflow_poll"]["answer"]["task"];
    assert_eq!(carried["task_id"], wake_id);
    assert_eq!(carried["workflow_task_turn"]["turn_sequence"], 2);
    assert_eq!(carried["workflow_task_pending_group_inputs"], applications);
    assert_eq!(carried["workflow_task_turn_inputs"], json!([]));
    assert_eq!(&claim_tracked_group(&app, worker, "carried-group-cancellation", 0).await, carried);
    let (status, failed) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{wake_id}/fail"),
        json!({"lease_owner":worker,"workflow_task_attempt":carried["workflow_task_attempt"],
            "failure":{"type":"RuntimeException","message":"replace the carried attempt"}}), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    let retry = claim_tracked_group(&app, worker, "retry-group-cancellation", 5).await;
    assert_eq!(retry["task_id"], failed["next_task_id"]);
    assert_eq!(retry["task_id"], carried["task_id"]);
    assert_eq!(retry["workflow_task_turn"], carried["workflow_task_turn"]);
    assert_eq!(retry["workflow_task_pending_group_inputs"], applications);
    assert_eq!(retry["workflow_task_turn_inputs"], json!([]));

    for (app, task) in [(&app, &retry), (&pending, &imported)] {
        complete_tracked_group(app, task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        let closed = export(app).await;
        assert_eq!(closed["history_complete"], true);
        assert_eq!(closed["workflow_task_turn_inputs"], applications);
        assert!(closed.get("workflow_task_group_wakes").is_none());
    }

    let closed_db = TestDatabase::new().await;
    let closed_runtime = closed_db.open().await.unwrap().with_workflow_group_inputs();
    let closed = router(closed_runtime.clone());
    for bundle in &child_exports {
        let (status, response) = import(&closed, bundle, false).await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
    }
    let (status, response) = import(&closed, &export(&app).await, false).await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    assert_eq!(export(&closed).await["workflow_task_turn_inputs"], applications);

    closed_runtime.close().await;
    closed_db.remove().await;
    pending_runtime.close().await;
    pending_db.remove().await;
    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn child_cancellation_after_the_frozen_cut_waits_for_the_next_turn() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_group_inputs();
    let app = router(runtime.clone());
    let worker = "tracked-frozen-cancellation";
    register_tracked_groups(&app, worker).await;
    let run = start(&app, "tracked-frozen-cancellation").await;
    let initial = claim_tracked_group(&app, worker, "initial", 0).await;
    let children = ["cancelled-after-cut", "cancelled-sibling-after-cut"];
    complete_tracked_group(&app, &initial, cancellation_fixture_groups(children)).await;
    for result in [1, 2] {
        let task = poll(&app, worker, "activity").await;
        assert_eq!(complete_activity(&app, &task, result).await.0, StatusCode::OK);
    }
    let claimed = claim_tracked_group(&app, worker, "frozen", 0).await;
    assert_eq!(claimed["workflow_task_turn"]["turn_sequence"], 2);
    let original = claimed["workflow_task_pending_group_inputs"].clone();
    assert_eq!(original.as_array().unwrap().len(), 1);
    let activity = &original[0]["history_sequence"];

    let leased_id = claimed["task_id"].as_str().unwrap();
    let (status, failed) = request_protocol(
        &app, "POST", &format!("/api/worker/workflow-tasks/{leased_id}/fail"),
        json!({"lease_owner":worker,"workflow_task_attempt":claimed["workflow_task_attempt"],
            "failure":{"type":"RuntimeException","message":"replace the writer with the frozen cut"}}), "1.24",
    ).await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    let replacement_id = failed["next_task_id"].as_str().unwrap();

    for id in children {
        let (status, response) = request(&app, "POST", &format!("/api/workflows/{id}/cancel"),
            json!({"reason":"cancel after the activity turn was frozen"})).await;
        assert!(status.is_success(), "{response}");
    }
    let path = format!("/api/workflows/tracked-frozen-cancellation/runs/{}/history/export?schema_version=3", run["run_id"].as_str().unwrap());
    let export = async || {
        let (status, bundle) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{bundle}");
        bundle
    };
    let ready = export().await;
    let cancellation = &ready["history_events"].as_array().unwrap().iter()
        .find(|event| event["type"] == "ChildRunCancelled" && event["payload"]["sequence"] == 3).unwrap()["sequence"];
    assert!(cancellation.as_i64().unwrap() > claimed["workflow_task_turn"]["history_start_sequence"].as_i64().unwrap());
    assert_eq!(ready["workflow_task_open_turn"]["workflow_task_id"], replacement_id);
    let wakes = ready["workflow_task_group_wakes"].as_array().unwrap();
    let replacement_wake = wakes.iter().find(|wake| wake["workflow_task_id"] == replacement_id).unwrap();
    assert_eq!(replacement_wake["history_sequences"], json!([activity]));
    assert_eq!(wakes.len(), 2);
    let successor = wakes.iter().find(|wake| wake["workflow_task_id"] != replacement_id).unwrap();
    assert_eq!(successor["history_sequences"], json!([cancellation]));

    let replacement = claim_tracked_group(&app, worker, "replacement", 5).await;
    assert_eq!(replacement["task_id"], replacement_id);
    assert_eq!(replacement["workflow_task_turn"], claimed["workflow_task_turn"]);
    assert_eq!(replacement["workflow_task_pending_group_inputs"], original);
    complete_tracked_group(&app, &replacement, json!([{
        "type":"record_version_marker", "change_id":"before-deferred-child",
        "version":1, "min_supported":1, "max_supported":1,
    }])).await;

    let next = claim_tracked_group(&app, worker, "cancellation-next-turn", 0).await;
    assert_eq!(&next["task_id"], &successor["workflow_task_id"]);
    assert_eq!(next["workflow_task_turn"]["turn_sequence"], 3);
    assert_eq!(next["workflow_task_turn_inputs"], original);
    let deferred = json!({"history_sequence":cancellation,"turn_sequence":3});
    assert_eq!(next["workflow_task_pending_group_inputs"], json!([deferred]));
    complete_tracked_group(&app, &next, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    let closed = export().await;
    assert_eq!(closed["history_complete"], true);
    assert_eq!(closed["workflow_task_turn_inputs"], json!([original[0], deferred]));

    runtime.close().await;
    database.remove().await;
}

/// A positive wait for a timer: it returns as soon as TimerFired is recorded.
/// The bound only limits how long a real failure takes to report, and allows
/// for the timer loop under a loaded CI database (Server #325).
const TIMER_FIRE_BOUND: std::time::Duration = std::time::Duration::from_secs(15);

async fn wait_for_timer(app: &Router, run: &Value) -> Value {
    let deadline = tokio::time::Instant::now() + TIMER_FIRE_BOUND;
    loop {
        let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
        if history
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["event_type"] == "TimerFired")
        {
            return history;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "original all-group timer did not fire"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

fn no_selection(history: &Value) {
    assert!(
        !history
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["event_type"] == "SelectionResolved")
    );
}

async fn complete_history(app: &Router, run: &Value) -> Value {
    let mut events = Vec::new();
    let mut cursor = None::<String>;
    loop {
        let mut path = format!(
            "/api/workflows/{}/runs/{}/history?page_size=100",
            run["workflow_id"].as_str().unwrap(),
            run["run_id"].as_str().unwrap()
        );
        if let Some(cursor) = &cursor {
            path.push_str(&format!("&next_page_token={cursor}"));
        }
        let (status, page) = request(app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        for event in page["events"].as_array().unwrap() {
            assert_eq!(event["sequence"], events.len() + 1);
            events.push(event.clone());
        }
        assert!(events.len() < 1000, "unexpected fixture history growth");
        let Some(next) = page["next_page_token"].as_str() else {
            return json!(events);
        };
        assert_ne!(cursor.as_deref(), Some(next));
        cursor = Some(next.to_owned());
    }
}

async fn seed_wait_clock(
    database: &TestDatabase,
    clocks: &[(i64, chrono::DateTime<chrono::Utc>)],
    task: &Value,
    started_sequence: i64,
) {
    // Isolated source fixture: retain the same physical IDs and authored order,
    // while controlling recorded/projected opening times down to a half-ms tie.
    macro_rules! seed {
        ($pool:expr,$wait:expr,$history:expr,$started:expr,$encode:expr) => {{
            let pool = $pool;
            for (sequence, at) in clocks {
                sqlx::query($wait)
                    .bind(($encode)(*at))
                    .bind(*sequence)
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query($history)
                    .bind(($encode)(*at))
                    .bind(*sequence + 2)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            let at = clocks
                .iter()
                .find(|(sequence, _)| *sequence == started_sequence)
                .unwrap()
                .1;
            sqlx::query($started)
                .bind(($encode)(at))
                .bind(task["task_id"].as_str().unwrap())
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }};
    }
    match database {
        TestDatabase::Sqlite(dir) => seed!(
            sqlx::SqlitePool::connect(&format!(
                "sqlite://{}",
                dir.path().join("runtime.sqlite").display()
            ))
            .await
            .unwrap(),
            "UPDATE workflow_run_waits SET opened_at=$1 WHERE kind='activity' AND sequence=$2",
            "UPDATE workflow_history_events SET recorded_at=$1 WHERE event_type='ActivityScheduled' AND sequence=$2",
            "UPDATE workflow_history_events SET recorded_at=$1 WHERE event_type='ActivityStarted' AND workflow_task_id=$2",
            |at: chrono::DateTime<chrono::Utc>| at
                .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
        ),
        TestDatabase::Postgres { options, .. } => seed!(
            sqlx::postgres::PgPoolOptions::new()
                .connect_with(options.as_ref().clone())
                .await
                .unwrap(),
            "UPDATE workflow_run_waits SET opened_at=$1 WHERE kind='activity' AND sequence=$2",
            "UPDATE workflow_history_events SET recorded_at=$1 WHERE event_type='ActivityScheduled' AND sequence=$2",
            "UPDATE workflow_history_events SET recorded_at=$1 WHERE event_type='ActivityStarted' AND workflow_task_id=$2",
            |at: chrono::DateTime<chrono::Utc>| at.naive_utc()
        ),
        TestDatabase::MySql { options, .. } => seed!(
            sqlx::mysql::MySqlPoolOptions::new()
                .connect_with(options.as_ref().clone())
                .await
                .unwrap(),
            "UPDATE workflow_run_waits SET opened_at=? WHERE kind='activity' AND sequence=?",
            "UPDATE workflow_history_events SET recorded_at=? WHERE event_type='ActivityScheduled' AND sequence=?",
            "UPDATE workflow_history_events SET recorded_at=? WHERE event_type='ActivityStarted' AND workflow_task_id=?",
            |at: chrono::DateTime<chrono::Utc>| at
        ),
    }
}

#[tokio::test]
async fn current_wait_order_uses_published_millisecond_ties_and_original_ids() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "clock-all", json!(["echo"]), json!(["echo_activity"])).await;
    let run = start(&app, "clock-all").await;
    let task = poll(&app, "clock-all", "workflow").await;
    assert_eq!(
        finish_task(&app, &task, all_activities(4)).await.0,
        StatusCode::OK
    );
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let mut members = history
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["event_type"] == "ActivityScheduled")
        .map(|event| {
            (
                event["payload"]["activity_execution_id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
                event["payload"]["sequence"].as_i64().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    members.sort();
    let dates = [
        "2026-01-02T03:04:05.123400Z",
        "2026-01-02T03:04:05.123100Z",
        "2026-01-02T03:04:05.123900Z",
        "2026-01-02T03:04:05.123500Z",
    ];
    let clocks = members
        .iter()
        .zip(dates)
        .map(|((_, sequence), at)| {
            (
                *sequence,
                chrono::DateTime::parse_from_rfc3339(at)
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            )
        })
        .collect::<Vec<_>>();
    let activity = poll(&app, "clock-all", "activity").await;
    assert!(activity.is_object());
    let sequence = members
        .iter()
        .find(|(id, _)| Some(id.as_str()) == activity["activity_execution_id"].as_str())
        .unwrap()
        .1;
    seed_wait_clock(&database, &clocks, &activity, sequence).await;
    // The start of another activity orders the waits again. It counts from now.
    let started = poll(&app, "clock-all", "activity").await;
    let started = members.iter().position(|(id, _)| Some(id.as_str()) == started["activity_execution_id"].as_str()).unwrap();
    let last = members.remove(started);
    members.push(last);
    let summary = observe(&database, &app, &run).await;
    let actual = summary["current_waits"]["waits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|wait| wait["dependency_id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        members
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>()
    );
    let repeated = run_observation_active_summaries::observe(&app, "default", &run).await;
    assert_eq!(
        repeated["current_waits"]["waits"],
        summary["current_waits"]["waits"]
    );
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn activity_barrier_keeps_out_of_order_results_and_later_wakeup_across_cold_nodes() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    register(
        &app,
        "all-worker",
        json!(["echo"]),
        json!(["echo_activity"]),
    )
    .await;
    let run = start(&app, "all-activities").await;
    let initial = poll(&app, "all-worker", "workflow").await;
    let commands = all_activities(3);
    let admitted = finish_task(&app, &initial, commands.clone()).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    assert_eq!(
        finish_task(&app, &initial, commands).await.1["recorded"],
        false
    );
    let original = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(original.as_array().unwrap().len(), 5);
    assert_eq!(
        observe(&database, &app, &run).await["current_waits"]["returned_count"],
        3
    );
    drop(app);
    first.close().await;

    let (one, two) = tokio::join!(database.open(), database.open());
    let (one, two) = (one.unwrap(), two.unwrap());
    let (app_a, app_b) = (router(one.clone()), router(two.clone()));
    let mut tasks = Vec::new();
    for _ in 0..3 {
        tasks.push(poll(&app_a, "all-worker", "activity").await);
    }
    tasks.sort_by_key(|task| {
        original
            .as_array()
            .unwrap()
            .iter()
            .position(|event| {
                event["event_type"] == "ActivityScheduled"
                    && event["payload"]["activity_execution_id"] == task["activity_execution_id"]
            })
            .unwrap()
    });
    for (index, task) in tasks.iter().enumerate() {
        assert_eq!(
            task["activity_execution_id"],
            original[index + 2]["payload"]["activity_execution_id"]
        );
        assert_eq!(task["arguments"], activity(index as i64)["arguments"]);
    }
    // Published PHP (ParallelChildGroup::shouldWakeParentOnActivityClosure)
    // keeps the barrier closed: a successful member wakes the workflow only
    // once every member has completed.
    let done = complete_activity(&app_b, &tasks[2], 9007199254740995).await;
    assert_eq!(done.0, StatusCode::OK, "{}", done.1);
    assert_eq!(done.1["next_task_id"], Value::Null, "{}", done.1);
    assert!(poll(&app_a, "all-worker", "workflow").await.is_null());
    observe(&database, &app_b, &run).await;
    let later = complete_activity(&app_b, &tasks[0], 9007199254740993).await;
    assert_eq!(later.0, StatusCode::OK, "{}", later.1);
    assert_eq!(later.1["next_task_id"], Value::Null, "{}", later.1);
    let last = complete_activity(&app_b, &tasks[1], 9007199254740994).await;
    assert_eq!(last.0, StatusCode::OK, "{}", last.1);
    assert!(last.1["next_task_id"].is_string(), "{}", last.1);
    let before_duplicate = run_history(&app_a, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(
        complete_activity(&app_a, &tasks[1], 9007199254740994)
            .await
            .1["recorded"],
        false
    );
    assert_eq!(
        run_history(&app_a, &run["workflow_id"], &run["run_id"]).await,
        before_duplicate
    );
    let resumed = poll(&app_a, "all-worker", "workflow").await;
    assert_eq!(resumed["task_id"], last.1["next_task_id"]);
    let result = envelope(Payload::Array(vec![
        Payload::Long(9007199254740993),
        Payload::Long(9007199254740994),
        Payload::Long(9007199254740995),
    ]));
    assert_eq!(
        finish_task(
            &app_b,
            &resumed,
            json!([{"type":"complete_workflow","result":result}])
        )
        .await
        .0,
        StatusCode::OK
    );
    let history = run_history(&app_a, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(
        &history.as_array().unwrap()[..5],
        original.as_array().unwrap()
    );
    no_selection(&history);
    assert_eq!(
        history.as_array().unwrap().last().unwrap()["payload"]["output"],
        result
    );
    observe(&database, &app_a, &run).await;
    assert!(poll(&app_b, "all-worker", "workflow").await.is_null());
    one.close().await;
    two.close().await;
    database.remove().await;
}

#[tokio::test]
async fn incomplete_or_malformed_groups_preserve_the_original_batch_and_lease() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(
        &app,
        "invalid-all",
        json!(["echo"]),
        json!(["echo_activity"]),
    )
    .await;
    let run = start(&app, "invalid-all").await;
    let initial = poll(&app, "invalid-all", "workflow").await;
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let valid = all_activities(2);
    let mut partial = valid.clone();
    partial.as_array_mut().unwrap().pop();
    let mut duplicate = valid.clone();
    duplicate[1] = duplicate[0].clone();
    let mut mismatch = valid.clone();
    mismatch[1]["parallel_group_path"][0]["parallel_group_size"] = json!(3);
    let mut missing = valid.clone();
    missing[0]
        .as_object_mut()
        .unwrap()
        .remove("parallel_group_path");
    let mut overflow = valid.clone();
    overflow[0]["parallel_group_base_sequence"] = json!(i64::MAX);
    let mut wrong_kind = valid.clone();
    wrong_kind[0]["parallel_group_kind"] = json!("timer");
    let mut path = valid.clone();
    path[0]["parallel_group_path"] = json!([]);
    let mut crossed = valid.clone();
    crossed[0]["parallel_group_path"]
        .as_array_mut()
        .unwrap()
        .insert(0, entry(2, 2, 0, "activity"));
    let mut mode = valid.clone();
    mode[0]["parallel_group_mode"] = json!("select");
    let mut incomplete_nested = all_activities(4);
    for index in 0..2 {
        incomplete_nested[index] = with_path(
            activity(index as i64),
            vec![
                entry(1, 4, index, "activity"),
                entry(1, 3, index, "activity"),
            ],
        );
    }
    for commands in [
        partial,
        duplicate,
        mismatch,
        missing,
        overflow,
        wrong_kind,
        path,
        crossed,
        mode,
        incomplete_nested,
    ] {
        let refused = finish_task(&app, &initial, commands).await;
        assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);
        assert_eq!(
            run_history(&app, &run["workflow_id"], &run["run_id"]).await,
            before
        );
        assert!(poll(&app, "invalid-all", "activity").await.is_null());
    }
    let shifted = json!(
        (0..2)
            .map(|index| with_path(
                activity(index),
                vec![entry(7, 2, index as usize, "activity")]
            ))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        finish_task(&app, &initial, shifted).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        run_history(&app, &run["workflow_id"], &run["run_id"]).await,
        before
    );
    let mut explicit = valid;
    for command in explicit.as_array_mut().unwrap() {
        command["parallel_group_mode"] = json!("all");
        command["parallel_group_path"][0]["parallel_group_mode"] = json!("all");
    }
    assert_eq!(
        finish_task(&app, &initial, explicit).await.0,
        StatusCode::OK
    );
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    for event in history.as_array().unwrap().iter().skip(2) {
        assert!(event["payload"].get("parallel_group_mode").is_none());
        assert!(
            event["payload"]["parallel_group_path"][0]
                .get("parallel_group_mode")
                .is_none()
        );
    }
    observe(&database, &app, &run).await;
    runtime.close().await;
    database.remove().await;
}

async fn fail_activity(app: &Router, task: &Value) -> (StatusCode, Value) {
    request(app,"POST",&format!("/api/worker/activity-tasks/{}/fail",task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"activity_attempt_id":task["activity_attempt_id"],
        "failure":{"type":"RuntimeException","message":"original all member λ","non_retryable":false}})).await
}

#[tokio::test]
async fn retry_and_terminal_failure_preserve_member_identity_and_sibling_completion() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    register(&app, "retry-all", json!(["echo"]), json!(["echo_activity"])).await;
    let run = start(&app, "retry-all").await;
    let initial = poll(&app, "retry-all", "workflow").await;
    let mut commands = all_activities(2);
    commands[0]["retry_policy"] = json!({"max_attempts":2,"backoff_seconds":[1]});
    assert_eq!(
        finish_task(&app, &initial, commands).await.0,
        StatusCode::OK
    );
    let member = poll(&app, "retry-all", "activity").await;
    let sibling = poll(&app, "retry-all", "activity").await;
    // Poll order is durable authored availability, not the returned result order.
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(
        member["activity_execution_id"],
        history[2]["payload"]["activity_execution_id"]
    );
    let failed = fail_activity(&app, &member).await;
    assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
    assert!(poll(&app, "retry-all", "workflow").await.is_null());
    let retry_history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let retry = retry_history
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["event_type"] == "ActivityRetryScheduled")
        .unwrap();
    assert_eq!(retry["payload"]["retry_backoff_seconds"], 1);
    assert_eq!(
        retry["payload"]["activity_execution_id"],
        member["activity_execution_id"]
    );
    assert_eq!(
        retry["payload"]["parallel_group_path"],
        history[2]["payload"]["parallel_group_path"]
    );
    observe(&database, &app, &run).await;
    assert_eq!(
        complete_activity(&app, &sibling, 9007199254740994).await.0,
        StatusCode::OK
    );
    // The sibling's completion leaves the barrier closed while the other
    // member's retry is pending, as in published PHP.
    assert!(poll(&app, "retry-all", "workflow").await.is_null());
    drop(app);
    first.close().await;
    let second = database.open().await.unwrap();
    let app = router(second.clone());
    assert_eq!(fail_activity(&app, &member).await.1["recorded"], false);
    let claimed = request(
        &app,
        "POST",
        "/api/worker/activity-tasks/poll",
        json!({"worker_id":"retry-all","task_queue":"test","timeout_seconds":2}),
    )
    .await;
    assert_eq!(claimed.0, StatusCode::OK, "{}", claimed.1);
    let next = &claimed.1["task"];
    assert!(next.is_object(), "{}", claimed.1);
    assert_eq!(
        next["activity_execution_id"],
        member["activity_execution_id"]
    );
    assert_ne!(next["task_id"], member["task_id"]);
    assert_ne!(next["activity_attempt_id"], member["activity_attempt_id"]);
    assert_eq!(next["attempt_number"], 2);
    assert_eq!(
        complete_activity(&app, &member, 7).await.0,
        StatusCode::CONFLICT
    );
    let terminal = fail_activity(&app, next).await;
    assert_eq!(terminal.0, StatusCode::OK, "{}", terminal.1);
    assert_eq!(fail_activity(&app, next).await.1["recorded"], false);
    observe(&database, &app, &run).await;
    let resumed = poll(&app, "retry-all", "workflow").await;
    assert_eq!(
        finish_task(
            &app,
            &resumed,
            json!([{"type":"complete_workflow","result":envelope(Payload::Boolean(false))}])
        )
        .await
        .0,
        StatusCode::OK
    );
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    no_selection(&history);
    assert_eq!(
        history
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["event_type"] == "ActivityFailed")
            .count(),
        1
    );
    observe(&database, &app, &run).await;
    second.close().await;
    database.remove().await;
}

#[tokio::test]
async fn timer_barrier_fires_zero_and_positive_members_once_on_competing_cold_nodes() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    register(&app, "all-timers", json!(["echo"]), json!([])).await;
    let run = start(&app, "all-timers").await;
    let task = poll(&app, "all-timers", "workflow").await;
    let commands = json!(
        [0, 1, 1]
            .into_iter()
            .enumerate()
            .map(|(index, delay)| with_path(
                json!({"type":"start_timer","delay_seconds":delay}),
                vec![entry(1, 3, index, "timer")]
            ))
            .collect::<Vec<_>>()
    );
    assert_eq!(finish_task(&app, &task, commands).await.0, StatusCode::OK);
    let prefix = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let scheduled = prefix
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["event_type"] == "TimerScheduled")
        .map(|event| event["payload"].clone())
        .collect::<Vec<_>>();
    assert_eq!(scheduled.len(), 3);
    drop(app);
    first.close().await;
    let (one, two) = tokio::join!(database.open(), database.open());
    let (one, two) = (one.unwrap(), two.unwrap());
    let (app_a, app_b) = (router(one.clone()), router(two.clone()));
    let deadline = tokio::time::Instant::now() + TIMER_FIRE_BOUND;
    let history = loop {
        let history = run_history(&app_b, &run["workflow_id"], &run["run_id"]).await;
        if history
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["event_type"] == "TimerFired")
            .count()
            == 3
        {
            break history;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "original all timers did not fire"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    for scheduled in &scheduled {
        let events = history
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| {
                event["event_type"] == "TimerFired"
                    && event["payload"]["timer_id"] == scheduled["timer_id"]
            })
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0]["payload"]["parallel_group_path"],
            scheduled["parallel_group_path"]
        );
        assert_eq!(events[0]["payload"]["fire_at"], scheduled["fire_at"]);
    }
    no_selection(&history);
    observe(&database, &app_b, &run).await;
    let resumed = poll(&app_a, "all-timers", "workflow").await;
    assert_eq!(
        finish_task(
            &app_b,
            &resumed,
            json!([{"type":"complete_workflow","result":envelope(Payload::Boolean(true))}])
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(poll(&app_b, "all-timers", "workflow").await.is_null());
    one.close().await;
    two.close().await;
    database.remove().await;
}

#[tokio::test]
async fn immediate_root_cancellation_retains_each_nested_member_and_original_timer() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(
        &app,
        "cancel-all",
        json!(["echo"]),
        json!(["echo_activity"]),
    )
    .await;
    let run = start(&app, "cancel-all").await;
    let task = poll(&app, "cancel-all", "workflow").await;
    let commands = json!([
        with_path(
            activity(0),
            vec![entry(1, 3, 0, "mixed"), entry(1, 2, 0, "activity")]
        ),
        with_path(
            activity(1),
            vec![entry(1, 3, 1, "mixed"), entry(1, 2, 1, "activity")]
        ),
        with_path(
            json!({"type":"start_timer","delay_seconds":60}),
            vec![entry(1, 3, 2, "mixed")]
        )
    ]);
    assert_eq!(finish_task(&app, &task, commands).await.0, StatusCode::OK);
    let leased = poll(&app, "cancel-all", "activity").await;
    let prefix = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let cancelled = request(
        &app,
        "POST",
        "/api/workflows/cancel-all/terminate",
        json!({"reason":"cancel original all barrier"}),
    )
    .await;
    assert!(cancelled.0.is_success(), "{}", cancelled.1);
    assert_eq!(
        complete_activity(&app, &leased, 42).await.0,
        StatusCode::CONFLICT
    );
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    for scheduled in prefix.as_array().unwrap().iter().filter(|event| {
        matches!(
            event["event_type"].as_str(),
            Some("ActivityScheduled" | "TimerScheduled")
        )
    }) {
        let (kind, key) = if scheduled["event_type"] == "ActivityScheduled" {
            ("ActivityCancelled", "activity_execution_id")
        } else {
            ("TimerCancelled", "timer_id")
        };
        let event = history
            .as_array()
            .unwrap()
            .iter()
            .find(|event| {
                event["event_type"] == kind && event["payload"][key] == scheduled["payload"][key]
            })
            .unwrap();
        assert_eq!(
            event["payload"]["parallel_group_path"],
            scheduled["payload"]["parallel_group_path"]
        );
        if kind == "TimerCancelled" {
            assert_eq!(event["payload"]["fire_at"], scheduled["payload"]["fire_at"]);
        }
    }
    no_selection(&history);
    observe(&database, &app, &run).await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn member_timeout_wakes_once_and_keeps_the_other_original_timer() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(
        &app,
        "expiry-all",
        json!(["echo"]),
        json!(["echo_activity"]),
    )
    .await;
    let run = start(&app, "expiry-all").await;
    let task = poll(&app, "expiry-all", "workflow").await;
    let mut member = activity(0);
    member["schedule_to_start_timeout"] = json!(1);
    let commands = json!([
        with_path(member, vec![entry(1, 2, 0, "mixed")]),
        with_path(
            json!({"type":"start_timer","delay_seconds":3}),
            vec![entry(1, 2, 1, "mixed")]
        )
    ]);
    assert_eq!(finish_task(&app, &task, commands).await.0, StatusCode::OK);
    let initial = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    observe(&database, &app, &run).await;
    let expired = request(
        &app,
        "POST",
        "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"expiry-all","task_queue":"test","timeout_seconds":2}),
    )
    .await;
    assert_eq!(expired.0, StatusCode::OK, "{}", expired.1);
    let replay = &expired.1["task"];
    assert!(replay.is_object(), "{}", expired.1);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(history[4]["event_type"], "ActivityTimedOut");
    assert_eq!(
        history[4]["payload"]["activity_execution_id"],
        initial[2]["payload"]["activity_execution_id"]
    );
    assert_eq!(
        history[4]["payload"]["parallel_group_path"],
        initial[2]["payload"]["parallel_group_path"]
    );
    let observation = observe(&database, &app, &run).await;
    assert_eq!(observation["current_waits"]["returned_count"], 1);
    // The worker waits for the group's timer instead of closing the run.
    let waiting=request(&app,"POST",&format!("/api/worker/workflow-tasks/{}/fail",replay["task_id"].as_str().unwrap()),
        json!({"lease_owner":replay["lease_owner"],"workflow_task_attempt":replay["workflow_task_attempt"],
            "failure":{"type":"WorkflowTaskWaitingForHistory","message":"original all timer is still pending"}})).await;
    assert_eq!(waiting.0, StatusCode::OK, "{}", waiting.1);
    // The member's timeout already woke the workflow. Published PHP's barrier
    // never reopens for the group's later successful closures, so the
    // original timer fires without another workflow task.
    let fired = wait_for_timer(&app, &run).await;
    assert!(poll(&app, "expiry-all", "workflow").await.is_null());
    no_selection(&fired);
    observe(&database, &app, &run).await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn full_batch_boundary_keeps_bounded_wait_reads_and_every_original_member() {
    for size in [1, 100] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        register(
            &app,
            "bounded-all",
            json!(["echo"]),
            json!(["echo_activity"]),
        )
        .await;
        let run = start(&app, "bounded-all").await;
        let task = poll(&app, "bounded-all", "workflow").await;
        let mut commands = all_activities(size);
        if size == 1 {
            let only = commands[0]["parallel_group_path"][0].clone();
            commands[0]["parallel_group_path"]
                .as_array_mut()
                .unwrap()
                .push(only);
        }
        assert_eq!(finish_task(&app, &task, commands).await.0, StatusCode::OK);
        let summary = observe(&database, &app, &run).await;
        assert_eq!(summary["current_waits"]["returned_count"], size.min(50));
        assert_eq!(summary["current_waits"]["has_more"], size > 50);
        assert_eq!(summary["history_fan_out"], size);
        let cancelled = request(
            &app,
            "POST",
            "/api/workflows/bounded-all/terminate",
            json!({"reason":"retire original bounded barrier"}),
        )
        .await;
        assert!(cancelled.0.is_success(), "{}", cancelled.1);
        let history = complete_history(&app, &run).await;
        assert_eq!(
            history
                .as_array()
                .unwrap()
                .iter()
                .filter(|event| event["event_type"] == "ActivityCancelled")
                .count(),
            size
        );
        no_selection(&history);
        observe(&database, &app, &run).await;
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn sqlite_projection_failure_rolls_back_the_entire_group_and_original_lease() {
    let database = TestDatabase::new().await;
    let TestDatabase::Sqlite(_) = &database else {
        return;
    };
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(
        &app,
        "rollback-all",
        json!(["echo"]),
        json!(["echo_activity"]),
    )
    .await;
    let run = start(&app, "rollback-all").await;
    let task = poll(&app, "rollback-all", "workflow").await;
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    database.execute("CREATE TRIGGER all_wait_fault BEFORE INSERT ON workflow_run_waits WHEN NEW.kind='activity' AND NEW.position=1 BEGIN SELECT RAISE(ABORT,'all wait projection fault'); END").await;
    assert_eq!(
        finish_task(&app, &task, all_activities(3)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        run_history(&app, &run["workflow_id"], &run["run_id"]).await,
        before
    );
    assert!(poll(&app, "rollback-all", "activity").await.is_null());
    database.execute("DROP TRIGGER all_wait_fault").await;
    assert_eq!(
        finish_task(&app, &task, all_activities(3)).await.0,
        StatusCode::OK
    );
    let member = poll(&app, "rollback-all", "activity").await;
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    database.execute("CREATE TRIGGER all_resolution_fault BEFORE UPDATE ON workflow_run_waits WHEN NEW.kind='activity' AND NEW.status='resolved' BEGIN SELECT RAISE(ABORT,'all resolution projection fault'); END").await;
    assert_eq!(
        complete_activity(&app, &member, 42).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        run_history(&app, &run["workflow_id"], &run["run_id"]).await,
        before
    );
    assert!(poll(&app, "rollback-all", "workflow").await.is_null());
    database.execute("DROP TRIGGER all_resolution_fault").await;
    assert_eq!(complete_activity(&app, &member, 42).await.0, StatusCode::OK);
    observe(&database, &app, &run).await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn nested_mixed_barrier_retains_all_paths_and_original_timer_after_cold_reopen() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    register(
        &app,
        "nested-worker",
        json!(["echo"]),
        json!(["echo_activity"]),
    )
    .await;
    let run = start(&app, "nested-all").await;
    let initial = poll(&app, "nested-worker", "workflow").await;
    let commands = json!([
        with_path(
            activity(0),
            vec![entry(1, 4, 0, "mixed"), entry(1, 2, 0, "activity")]
        ),
        with_path(
            activity(1),
            vec![entry(1, 4, 1, "mixed"), entry(1, 2, 1, "activity")]
        ),
        with_path(
            json!({"type":"start_timer","delay_seconds":1}),
            vec![entry(1, 4, 2, "mixed"), entry(3, 2, 0, "mixed")]
        ),
        with_path(
            activity(2),
            vec![entry(1, 4, 3, "mixed"), entry(3, 2, 1, "mixed")]
        )
    ]);
    let admitted = finish_task(&app, &initial, commands.clone()).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    let prefix = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    for index in 0..4 {
        assert_eq!(
            prefix[index + 2]["payload"]["parallel_group_path"],
            commands[index]["parallel_group_path"]
        );
    }
    assert_eq!(
        observe(&database, &app, &run).await["current_waits"]["returned_count"],
        4
    );
    drop(app);
    first.close().await;
    let second = database.open().await.unwrap();
    let app = router(second.clone());
    let fired = wait_for_timer(&app, &run).await;
    assert_eq!(&fired.as_array().unwrap()[..6], prefix.as_array().unwrap());
    let timer = fired
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["event_type"] == "TimerFired")
        .unwrap();
    assert_eq!(
        timer["payload"]["parallel_group_path"],
        commands[2]["parallel_group_path"]
    );
    assert_eq!(
        timer["payload"]["timer_id"],
        prefix[4]["payload"]["timer_id"]
    );
    assert_eq!(
        observe(&database, &app, &run).await["current_waits"]["returned_count"],
        3
    );
    for _ in 0..3 {
        let activity = poll(&app, "nested-worker", "activity").await;
        assert_eq!(
            complete_activity(&app, &activity, 42).await.0,
            StatusCode::OK
        );
    }
    let resumed = poll(&app, "nested-worker", "workflow").await;
    assert_eq!(
        finish_task(
            &app,
            &resumed,
            json!([{"type":"complete_workflow","result":envelope(Payload::Long(42))}])
        )
        .await
        .0,
        StatusCode::OK
    );
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    no_selection(&history);
    observe(&database, &app, &run).await;
    second.close().await;
    database.remove().await;
}

// Published PHP's RunTimerTask creates no workflow task for a timer whose
// all-of group still has an unfired member (shouldWakeParentOnTimerClosure).
// A replaced worker woken early would replay a partly fired group.
#[tokio::test]
async fn a_timer_group_wakes_the_workflow_only_after_its_last_member_fires() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "staggered", json!(["echo"]), json!([])).await;
    let run = start(&app, "staggered-timers").await;
    let task = poll(&app, "staggered", "workflow").await;
    let commands = json!([0, 2].into_iter().enumerate().map(|(index, delay)| with_path(
        json!({"type":"start_timer","delay_seconds":delay}), vec![entry(1, 2, index, "timer")])).collect::<Vec<_>>());
    assert_eq!(finish_task(&app, &task, commands).await.0, StatusCode::OK);
    let fired = |history: &Value| history.as_array().unwrap().iter().filter(|event| event["event_type"] == "TimerFired").count();
    let first = wait_for_timer(&app, &run).await;
    assert_eq!(fired(&first), 1, "{first}");
    let waiting = request(&app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"staggered","task_queue":"test","timeout_seconds":1})).await;
    assert!(waiting.1["task"].is_null(), "{}", waiting.1);
    let deadline = tokio::time::Instant::now() + TIMER_FIRE_BOUND;
    while fired(&run_history(&app, &run["workflow_id"], &run["run_id"]).await) < 2 {
        assert!(tokio::time::Instant::now() < deadline, "the second timer did not fire");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let resumed = poll(&app, "staggered", "workflow").await;
    assert!(resumed["task_id"].is_string(), "{resumed}");
    let complete = json!([{"type":"complete_workflow","result":envelope(Payload::Null)}]);
    assert_eq!(finish_task(&app, &resumed, complete).await.0, StatusCode::OK);
    runtime.close().await;
    database.remove().await;
}
