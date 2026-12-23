use super::*;

fn failure(task: &Value) -> Value {
    json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
        "failure":{"type":"RuntimeException","message":"temporary processor unavailable λ"}})
}

async fn report(app: &Router, task: &Value, body: Value) -> (StatusCode, Value) {
    request(
        app,
        "POST",
        &format!(
            "/api/worker/workflow-tasks/{}/fail",
            task["task_id"].as_str().unwrap()
        ),
        body,
    )
    .await
}

pub(super) async fn rows(database: &TestDatabase, sql: &'static str) -> i64 {
    // Counted after the projections of what the test did before it.
    summaries_settled(database).await;
    match database {
        TestDatabase::Sqlite(dir) => {
            let pool = sqlx::SqlitePool::connect(&format!(
                "sqlite://{}",
                dir.path().join("runtime.sqlite").display()
            ))
            .await
            .unwrap();
            let count = sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap();
            pool.close().await;
            count
        }
        TestDatabase::Postgres { options, .. } => {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .connect_with(options.as_ref().clone())
                .await
                .unwrap();
            let count = sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap();
            pool.close().await;
            count
        }
        TestDatabase::MySql { options, .. } => {
            let pool = sqlx::mysql::MySqlPoolOptions::new()
                .connect_with(options.as_ref().clone())
                .await
                .unwrap();
            let count = sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap();
            pool.close().await;
            count
        }
    }
}

#[tokio::test]
async fn ordinary_retry_survives_restarts_with_routing_attempts_and_original_history() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    register(&app, "retry-worker", json!(["echo"]), json!([])).await;
    let started = start(&app, "retry-original").await;
    database.execute("UPDATE workflow_tasks SET connection='retry-connection',priority=3,fairness_key='retry-class',fairness_weight=7").await;
    let original = poll(&app, "retry-worker", "workflow").await;
    let prefix = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let accepted = report(&app, &original, failure(&original)).await;
    assert_eq!(accepted.0, StatusCode::OK, "{}", accepted.1);
    assert_eq!(accepted.1["recorded"], true);
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE status='ready' AND attempt_count=1 AND connection='retry-connection' AND queue='test' AND priority=3 AND fairness_key='retry-class' AND fairness_weight=7").await, 1);
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE status='failed' AND last_error='temporary processor unavailable λ' AND lease_expires_at IS NULL").await, 1);
    drop(app);
    first.close().await;
    let second = database.open().await.unwrap();
    let app = router(second.clone());
    let next = poll_with_timeout(&app, "retry-worker", "workflow", 5).await;
    assert_eq!(next["task_id"], accepted.1["next_task_id"]);
    assert_ne!(next["task_id"], original["task_id"]);
    assert_eq!(next["run_id"], started["run_id"]);
    assert_eq!(next["workflow_task_attempt"], 2);
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE status='leased' AND attempt_count=2 AND connection='retry-connection' AND queue='test' AND priority=3 AND fairness_key='retry-class' AND fairness_weight=7").await, 1);
    assert_eq!(
        report(&app, &original, failure(&original)).await.0,
        StatusCode::CONFLICT
    );
    let mut stale = failure(&next);
    stale["workflow_task_attempt"] = json!(1);
    assert_eq!(report(&app, &next, stale).await.0, StatusCode::CONFLICT);
    let accepted = report(&app, &next, failure(&next)).await;
    assert_eq!(accepted.0, StatusCode::OK, "{}", accepted.1);
    assert_eq!(
        run_history(&app, &started["workflow_id"], &started["run_id"]).await,
        prefix
    );
    drop(app);
    second.close().await;
    let third = database.open().await.unwrap();
    let app = router(third.clone());
    let last = poll_with_timeout(&app, "retry-worker", "workflow", 5).await;
    assert_eq!(last["task_id"], accepted.1["next_task_id"]);
    assert_eq!(last["workflow_task_attempt"], 3);
    assert_eq!(last["run_id"], started["run_id"]);
    assert_eq!(
        finish_task(
            &app,
            &last,
            json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}])
        )
        .await
        .0,
        StatusCode::OK
    );
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(
        &history.as_array().unwrap()[..2],
        prefix.as_array().unwrap()
    );
    assert_eq!(history.as_array().unwrap().len(), 3);
    assert_eq!(history[2]["event_type"], "WorkflowCompleted");
    assert_eq!(poll(&app, "retry-worker", "workflow").await, Value::Null);
    let terminal = report(&app, &last, failure(&last)).await;
    assert_eq!(terminal.0, StatusCode::CONFLICT);
    assert_eq!(terminal.1["reason"], "run_closed");
    third.close().await;
    database.remove().await;
}

#[tokio::test]
async fn targeted_retry_repair_advances_one_task_and_retains_the_receipt() {
    let database = TestDatabase::new().await;
    let first_runtime = database.open().await.unwrap();
    let second_runtime = database.open().await.unwrap();
    let a = router(first_runtime.clone());
    let b = router(second_runtime.clone());
    register(&a, "retry-repair-worker", json!(["echo"]), json!([])).await;
    let started = start(&a, "targeted-retry").await;
    let first = poll(&a, "retry-repair-worker", "workflow").await;
    let report = report(&a, &first, failure(&first)).await;
    assert_eq!(report.0, StatusCode::OK, "{}", report.1);
    let retry = report.1["next_task_id"].as_str().unwrap();
    // Leave enough delay for the concurrent control-plane calls on slow CI.
    let delay = match &database {
        TestDatabase::Sqlite(_) => "UPDATE workflow_tasks SET available_at=strftime('%Y-%m-%d %H:%M:%f', 'now', '+2 minutes') WHERE status='ready'",
        TestDatabase::Postgres { .. } => "UPDATE workflow_tasks SET available_at=(CURRENT_TIMESTAMP AT TIME ZONE 'UTC') + INTERVAL '2 minutes' WHERE status='ready'",
        TestDatabase::MySql { .. } => "UPDATE workflow_tasks SET available_at=UTC_TIMESTAMP(6) + INTERVAL 2 MINUTE WHERE status='ready'",
    };
    database.execute(delay).await;
    let prefix = run_history(&a, &started["workflow_id"], &started["run_id"]).await;
    let path = format!("/api/workflows/targeted-retry/runs/{}/repair", started["run_id"].as_str().unwrap());
    let repair = json!({"request_id":"retry-after-deploy", "retry_task_id":retry});

    let missing_key = request(&a, "POST", &path, json!({"retry_task_id":retry})).await;
    assert_eq!(missing_key.0, StatusCode::UNPROCESSABLE_ENTITY);
    let other = request(&a, "POST", &path, json!({"request_id":"old-task", "retry_task_id":first["task_id"]})).await;
    assert_eq!((other.0, &other.1["outcome"]), (StatusCode::OK, &json!("repair_not_needed")), "{}", other.1);
    assert!(poll(&a, "retry-repair-worker", "workflow").await.is_null());

    let (one, two) = tokio::join!(request(&a, "POST", &path, repair.clone()), request(&b, "POST", &path, repair.clone()));
    let (recorded, retained) = if one.1["retained"] == false { (one, two) } else { (two, one) };
    assert_eq!((recorded.0, &recorded.1["outcome"]), (StatusCode::OK, &json!("repair_dispatched")), "{}", recorded.1);
    assert_eq!(recorded.1["retry_task_id"], retry);
    assert_eq!(recorded.1["target_scope"], "run");
    assert_eq!(recorded.1["requested_run_id"], started["run_id"]);
    assert_eq!((retained.0, &retained.1["retained"]), (StatusCode::OK, &json!(true)), "{}", retained.1);
    assert_eq!(retained.1["command_id"], recorded.1["command_id"]);
    assert_eq!(retained.1["command_sequence"], recorded.1["command_sequence"]);

    let conflict = request(&b, "POST", &path, json!({"request_id":"retry-after-deploy", "retry_task_id":first["task_id"]})).await;
    assert_eq!((conflict.0, &conflict.1["reason"]), (StatusCode::CONFLICT, &json!("request_id_conflict")), "{}", conflict.1);
    let next = poll(&b, "retry-repair-worker", "workflow").await;
    assert_eq!(next["task_id"], retry);
    assert_eq!(next["workflow_task_attempt"], 2);
    assert_eq!(run_history(&b, &started["workflow_id"], &started["run_id"]).await, prefix);
    let completed = finish_task(&b, &next, json!([{"type":"complete_workflow","result":envelope(Payload::Long(9))}])).await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    let receipt = request(&a, "POST", &path, repair).await;
    assert_eq!((receipt.0, &receipt.1["retained"]), (StatusCode::OK, &json!(true)), "{}", receipt.1);
    assert_eq!(receipt.1["command_id"], recorded.1["command_id"]);
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_commands WHERE command_type='repair'").await, 2);
    first_runtime.close().await;
    second_runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn duplicate_failures_from_two_runtimes_create_one_retry() {
    let database = TestDatabase::new().await;
    let one = database.open().await.unwrap();
    let two = database.open().await.unwrap();
    let a = router(one.clone());
    let b = router(two.clone());
    register(&a, "retry-worker", json!(["echo"]), json!([])).await;
    let started = start(&a, "retry-race").await;
    let task = poll(&a, "retry-worker", "workflow").await;
    let (left, right) = tokio::join!(
        report(&a, &task, failure(&task)),
        report(&b, &task, failure(&task))
    );
    let (accepted, refused) = if left.0 == StatusCode::OK {
        (left, right)
    } else {
        (right, left)
    };
    assert_eq!(accepted.0, StatusCode::OK, "{}", accepted.1);
    assert_eq!(refused.0, StatusCode::CONFLICT, "{}", refused.1);
    assert_eq!(refused.1["reason"], "task_not_leased");
    assert_eq!(
        rows(
            &database,
            "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='workflow'"
        )
        .await,
        2
    );
    let next = poll_with_timeout(&a, "retry-worker", "workflow", 5).await;
    assert_eq!(next["task_id"], accepted.1["next_task_id"]);
    assert_eq!(next["workflow_task_attempt"], 2);
    assert_eq!(next["run_id"], started["run_id"]);
    assert_eq!(poll(&b, "retry-worker", "workflow").await, Value::Null);
    one.close().await;
    two.close().await;
    database.remove().await;
}

#[tokio::test]
async fn concurrent_failure_and_completion_have_one_committed_outcome() {
    let database = TestDatabase::new().await;
    let one = database.open().await.unwrap();
    let two = database.open().await.unwrap();
    let a = router(one.clone());
    let b = router(two.clone());
    register(&a, "retry-worker", json!(["echo"]), json!([])).await;
    let started = start(&a, "retry-completion-race").await;
    let task = poll(&a, "retry-worker", "workflow").await;
    let commands =
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}]);
    let (failed, completed) = tokio::join!(
        report(&a, &task, failure(&task)),
        finish_task(&b, &task, commands.clone())
    );
    if failed.0 == StatusCode::OK {
        assert_eq!(completed.0, StatusCode::CONFLICT, "{}", completed.1);
        let next = poll_with_timeout(&a, "retry-worker", "workflow", 5).await;
        assert_eq!(next["task_id"], failed.1["next_task_id"]);
        assert_eq!(finish_task(&a, &next, commands).await.0, StatusCode::OK);
    } else {
        assert_eq!(failed.0, StatusCode::CONFLICT, "{}", failed.1);
        assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    }
    let history = run_history(&a, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(history.as_array().unwrap().len(), 3);
    assert_eq!(history[2]["event_type"], "WorkflowCompleted");
    assert_eq!(poll(&a, "retry-worker", "workflow").await, Value::Null);
    one.close().await;
    two.close().await;
    database.remove().await;
}

#[tokio::test]
async fn invalid_reports_leave_the_original_lease_usable() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "retry-worker", json!(["echo"]), json!([])).await;
    start(&app, "retry-refusals").await;
    let task = poll(&app, "retry-worker", "workflow").await;
    // Replay-blocking reports are recorded, as PHP does; see
    // `every_replay_blocking_failure_is_recorded_without_a_retry_like_php`.
    for value in [
        json!({"message":"temporary","sequence":0}),
        json!({"message":"temporary","type":7}),
    ] {
        let mut body = failure(&task);
        body["failure"] = value;
        assert_eq!(
            published_schemas::refusing("invalid failure report vector", report(&app, &task, body))
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            rows(
                &database,
                "SELECT COUNT(*) FROM workflow_tasks WHERE status='leased'"
            )
            .await,
            1
        );
        assert_eq!(
            rows(
                &database,
                "SELECT COUNT(*) FROM workflow_tasks WHERE status='failed'"
            )
            .await,
            0
        );
    }
    assert_eq!(
        finish_task(
            &app,
            &task,
            json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}])
        )
        .await
        .0,
        StatusCode::OK
    );
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn published_rust_replay_reports_keep_absent_fields_and_require_original_task_repair() {
    for (index, reason) in [
        "version_marker_incompatible_range",
        "activity_retry_policy_mismatch",
    ]
    .into_iter()
    .enumerate()
    {
        let database = TestDatabase::new().await;
        let first = database.open().await.unwrap();
        let app = router(first.clone());
        register(&app, "rust-replay-worker", json!(["echo"]), json!([])).await;
        let started = start(&app, &format!("rust-replay-{index}")).await;
        let task = poll(&app, "rust-replay-worker", "workflow").await;
        let prefix = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        let body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "failure":{"type":"RustWorkflowTaskFailure",
                "message":format!("non-deterministic workflow replay ({reason}) at sequence Some(1): recorded workflow command differs from current code")}});
        let accepted = report(&app, &task, body.clone()).await;
        assert_eq!(accepted.0, StatusCode::OK, "{}", accepted.1);
        assert_eq!(accepted.1["next_task_id"], Value::Null);
        assert_eq!(report(&app, &task, body).await.0, StatusCode::CONFLICT);
        assert_eq!(
            poll(&app, "rust-replay-worker", "workflow").await,
            Value::Null
        );
        assert_eq!(
            run_history(&app, &started["workflow_id"], &started["run_id"]).await,
            prefix
        );
        drop(app);
        first.close().await;

        let second = database.open().await.unwrap();
        let app = router(second.clone());
        let path = format!(
            "/api/workflows/{}/runs/{}",
            started["workflow_id"].as_str().unwrap(),
            started["run_id"].as_str().unwrap()
        );
        let debug = request(&app, "GET", &format!("{path}/debug"), Value::Null).await;
        assert_eq!(debug.0, StatusCode::OK, "{}", debug.1);
        let failure = &debug.1["latest_workflow_task_failure"];
        assert_eq!(failure["type"], "RustWorkflowTaskFailure");
        assert_eq!(failure["replay_blocked"], true);
        assert!(failure.get("reason").is_none());
        assert!(failure.get("sequence").is_none());
        assert_eq!(
            poll(&app, "rust-replay-worker", "workflow").await,
            Value::Null
        );
        assert_eq!(
            request(&app, "POST", &format!("{path}/repair"), json!({}))
                .await
                .0,
            StatusCode::OK
        );
        let repaired = poll(&app, "rust-replay-worker", "workflow").await;
        assert_eq!(repaired["task_id"], task["task_id"]);
        assert_eq!(repaired["workflow_task_attempt"], 2);
        assert_eq!(finish_task(&app, &repaired, json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}])).await.0, StatusCode::OK);
        let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        assert_eq!(
            &history.as_array().unwrap()[..2],
            prefix.as_array().unwrap()
        );
        assert_eq!(history[2]["event_type"], "RepairRequested");
        assert_eq!(history[3]["event_type"], "WorkflowCompleted");
        second.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn worker_reported_range_failure_requires_explicit_original_task_repair_across_restarts() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    register(&app, "range-worker", json!(["echo"]), json!([])).await;
    let started = start(&app, "range-blocked").await;
    let task = poll(&app, "range-worker", "workflow").await;
    let prefix = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let mut body = failure(&task);
    body["failure"] = json!({
        "message":"Recorded version 1 is outside supported range 2..2.",
        "type":"DurableWorkflow\\Exception\\NonDeterministicWorkflow",
        "reason":"version_marker_incompatible_range",
        "sequence":1
    });
    let mut stale = body.clone();
    stale["workflow_task_attempt"] = json!(0);
    assert_eq!(
        published_schemas::refusing("workflow task attempt 0, below the minimum", report(&app, &task, stale))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let mut foreign = body.clone();
    foreign["lease_owner"] = json!("another-worker");
    assert_eq!(report(&app, &task, foreign).await.0, StatusCode::CONFLICT);
    let accepted = report(&app, &task, body.clone()).await;
    assert_eq!(accepted.0, StatusCode::OK, "{}", accepted.1);
    assert_eq!(accepted.1["recorded"], true);
    assert_eq!(accepted.1["next_task_id"], Value::Null);
    let blocked_summary =
        run_observation_active_summaries::observe(&app, "default", &started).await;
    assert_eq!(blocked_summary["liveness_state"], "workflow_replay_blocked");
    assert_eq!(
        blocked_summary["liveness_reason"],
        "Recorded version 1 is outside supported range 2..2."
    );
    assert_eq!(
        blocked_summary["history_event_count"],
        prefix.as_array().unwrap().len()
    );
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE status='failed' AND attempt_count=1 AND repair_count=0 AND lease_expires_at IS NULL").await, 1);
    assert_eq!(
        rows(
            &database,
            "SELECT COUNT(*) FROM workflow_tasks WHERE status IN ('ready','leased')"
        )
        .await,
        0
    );
    assert_eq!(
        rows(
            &database,
            "SELECT COUNT(*) FROM workflow_runs WHERE status='pending'"
        )
        .await,
        1
    );
    assert_eq!(
        rows(&database, "SELECT COUNT(*) FROM workflow_failures").await,
        0
    );
    assert_eq!(
        report(&app, &task, body.clone()).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        run_history(&app, &started["workflow_id"], &started["run_id"]).await,
        prefix
    );
    drop(app);
    first.close().await;
    let second = database.open().await.unwrap();
    let app = router(second.clone());
    assert_eq!(poll(&app, "range-worker", "workflow").await, Value::Null);
    assert_eq!(
        report(&app, &task, body.clone()).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        rows(
            &database,
            "SELECT COUNT(*) FROM workflow_tasks WHERE status='failed'"
        )
        .await,
        1
    );
    assert_eq!(
        run_history(&app, &started["workflow_id"], &started["run_id"]).await,
        prefix
    );
    let repair_path = format!(
        "/api/workflows/{}/runs/{}/repair",
        started["workflow_id"].as_str().unwrap(),
        started["run_id"].as_str().unwrap()
    );
    let historical = request(
        &app,
        "POST",
        &format!(
            "/api/workflows/{}/runs/another-run/repair",
            started["workflow_id"].as_str().unwrap()
        ),
        json!({}),
    )
    .await;
    assert_eq!(historical.0, StatusCode::CONFLICT);
    assert_eq!(historical.1["reason"], "historical_run_command_rejected");
    assert_eq!(
        request(&app, "POST", &repair_path, json!({"request_id":42}))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (exhausted_sequence, exhausted_repairs) = match &database {
        TestDatabase::Sqlite(_) => (
            "UPDATE workflow_runs SET last_command_sequence=9223372036854775807",
            "UPDATE workflow_tasks SET repair_count=9223372036854775807",
        ),
        TestDatabase::Postgres { .. } => (
            "UPDATE workflow_runs SET last_command_sequence=2147483647",
            "UPDATE workflow_tasks SET repair_count=2147483647",
        ),
        TestDatabase::MySql { .. } => (
            "UPDATE workflow_runs SET last_command_sequence=4294967295",
            "UPDATE workflow_tasks SET repair_count=4294967295",
        ),
    };
    database.execute(exhausted_sequence).await;
    assert_eq!(
        request(&app, "POST", &repair_path, json!({})).await.1["reason"],
        "command_sequence_exhausted"
    );
    assert_eq!(
        rows(
            &database,
            "SELECT COUNT(*) FROM workflow_tasks WHERE status='failed' AND repair_count=0"
        )
        .await,
        1
    );
    assert_eq!(
        run_history(&app, &started["workflow_id"], &started["run_id"]).await,
        prefix
    );
    database
        .execute("UPDATE workflow_runs SET last_command_sequence=1")
        .await;
    database.execute(exhausted_repairs).await;
    assert_eq!(
        request(&app, "POST", &repair_path, json!({})).await.1["reason"],
        "repair_count_exhausted"
    );
    assert_eq!(
        rows(
            &database,
            "SELECT COUNT(*) FROM workflow_tasks WHERE status='failed' AND lease_expires_at IS NULL"
        )
        .await,
        1
    );
    assert_eq!(
        run_history(&app, &started["workflow_id"], &started["run_id"]).await,
        prefix
    );
    database
        .execute("UPDATE workflow_tasks SET repair_count=0")
        .await;
    // Match the published SDK: JSON content type, but zero body bytes.
    let req = Request::builder()
        .method("POST")
        .uri(&repair_path)
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-namespace", "default")
        .header("x-durable-workflow-control-plane-version", "2")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let repaired: Value = serde_json::from_slice(
        &to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(repaired["outcome"], "repair_dispatched");
    let repaired_summary =
        run_observation_active_summaries::observe(&app, "default", &started).await;
    assert_eq!(repaired_summary["liveness_state"], "workflow_task_ready");
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_run_summaries WHERE task_problem=TRUE AND repair_blocked_reason='repair_not_needed' AND next_task_status='ready'").await, 1);
    assert_eq!(repaired["target_scope"], "instance");
    assert_eq!(repaired["requested_run_id"], Value::Null);
    assert_eq!(repaired["resolved_run_id"], started["run_id"]);
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE status='ready' AND attempt_count=1 AND repair_count=1 AND lease_owner IS NULL AND lease_expires_at IS NULL AND last_error IS NULL").await, 1);
    // PHP dispatches the repaired task, so it is not overdue right after.
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE status='ready' AND repair_count=1 AND last_dispatched_at>=updated_at AND last_dispatch_attempt_at=last_dispatched_at").await, 1);
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_commands WHERE command_type='repair' AND target_scope='instance' AND requested_workflow_run_id IS NULL").await, 1);
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(
        &history.as_array().unwrap()[..prefix.as_array().unwrap().len()],
        prefix.as_array().unwrap()
    );
    let repair = history.as_array().unwrap().last().unwrap();
    assert_eq!(repair["event_type"], "RepairRequested");
    assert_eq!(repair["payload"]["task_id"], task["task_id"]);
    assert_eq!(
        repair["payload"]["liveness_state"],
        "workflow_replay_blocked"
    );
    assert_eq!(repair["payload"]["wait_kind"], Value::Null);
    let decoded = ValueCodec::new()
        .unwrap()
        .decode(
            repair["payload"]["command"]["payload"]["blob"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(
        decoded,
        Payload::Map(std::collections::BTreeMap::from([
            (
                "liveness_state".into(),
                Payload::String("workflow_replay_blocked".into())
            ),
            ("wait_kind".into(), Payload::Null),
            (
                "task_id".into(),
                Payload::String(task["task_id"].as_str().unwrap().into())
            ),
            ("task_type".into(), Payload::String("workflow".into())),
        ]))
    );
    // As in PHP, repairing again records that no repair was needed.
    let again = request(&app, "POST", &repair_path, json!({})).await;
    assert_eq!(again.0, StatusCode::OK, "{}", again.1);
    assert_eq!(again.1["outcome"], "repair_not_needed");
    assert_eq!(
        report(&app, &task, body.clone()).await.0,
        StatusCode::CONFLICT
    );
    drop(app);
    second.close().await;
    let third = database.open().await.unwrap();
    let app = router(third.clone());
    register(&app, "restored-worker", json!(["echo"]), json!([])).await;
    let resumed = poll(&app, "restored-worker", "workflow").await;
    assert_eq!(resumed["task_id"], task["task_id"]);
    assert_eq!(resumed["run_id"], started["run_id"]);
    assert_eq!(resumed["workflow_task_attempt"], 2);
    assert_ne!(resumed["lease_owner"], task["lease_owner"]);
    assert_eq!(report(&app, &task, body).await.0, StatusCode::CONFLICT);
    assert_eq!(
        finish_task(
            &app,
            &resumed,
            json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}])
        )
        .await
        .0,
        StatusCode::OK
    );
    let completed = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(
        &completed.as_array().unwrap()[..history.as_array().unwrap().len()],
        history.as_array().unwrap()
    );
    assert_eq!(
        completed.as_array().unwrap().last().unwrap()["event_type"],
        "WorkflowCompleted"
    );
    assert_eq!(poll(&app, "restored-worker", "workflow").await, Value::Null);
    third.close().await;
    database.remove().await;
}

#[tokio::test]
async fn two_nodes_commit_one_range_repair_with_server_derived_audit_identity() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let second = database.open().await.unwrap();
    let a = router(first.clone());
    let b = router(second.clone());
    register(&a, "range-worker", json!(["echo"]), json!([])).await;
    let started = start(&a, "range-repair-race").await;
    let task = poll(&a, "range-worker", "workflow").await;
    let mut body = failure(&task);
    body["failure"] = json!({"message":"Recorded version 1 is outside range 2..2.",
        "type":"DurableWorkflow\\Exception\\NonDeterministicWorkflow", "reason":"version_marker_incompatible_range","sequence":1});
    assert_eq!(report(&a, &task, body).await.0, StatusCode::OK);
    let path = format!(
        "/api/workflows/{}/runs/{}/repair",
        started["workflow_id"].as_str().unwrap(),
        started["run_id"].as_str().unwrap()
    );
    let spoof = json!({"request_id":"original repair λ","principal":{"type":"auth:token","id":"forged"},
        "context":{"principal":{"id":"forged"}},"target_scope":"run"});
    let (left, right) = tokio::join!(
        request(&a, "POST", &path, spoof),
        request(&b, "POST", &path, json!({}))
    );
    // One repair dispatches the task. As in PHP, the other then finds
    // nothing to repair and records that.
    assert_eq!((left.0, right.0), (StatusCode::OK, StatusCode::OK), "{} {}", left.1, right.1);
    let mut outcomes = [left.1["outcome"].clone(), right.1["outcome"].clone()];
    outcomes.sort_by_key(|outcome| outcome.to_string());
    assert_eq!(outcomes, [json!("repair_dispatched"), json!("repair_not_needed")]);
    assert_eq!(
        rows(
            &database,
            "SELECT COUNT(*) FROM workflow_commands WHERE command_type='repair'"
        )
        .await,
        2
    );
    assert_eq!(
        rows(
            &database,
            "SELECT COUNT(*) FROM workflow_tasks WHERE status='ready' AND repair_count=1"
        )
        .await,
        1
    );
    let history = run_history(&a, &started["workflow_id"], &started["run_id"]).await;
    let repair = &history.as_array().unwrap().last().unwrap()["payload"]["command"];
    assert_eq!(
        repair["context"]["principal"],
        json!({"type":"auth:token","id":"legacy-token","label":"Admin"})
    );
    assert_eq!(repair["principal_id"], "legacy-token");
    assert_eq!(repair["request_path"], path);
    assert_eq!(repair["target_scope"], "instance");
    first.close().await;
    second.close().await;
    database.remove().await;
}

// Published PHP records every failure `workflowTaskFailureBlocksReplay`
// matches, not only the range cases: a structured replay reason, an SDK's
// nondeterminism error, or an encoding failure after the server refused the
// completion. The task stays failed with its replay block and no retry, and
// the run waits for repair.
#[tokio::test]
async fn every_replay_blocking_failure_is_recorded_without_a_retry_like_php() {
    for (index, failure) in [
        json!({"type":"DurableWorkflow\\Exception\\NonDeterministicWorkflow","message":"Recorded command differs.",
            "reason":"workflow_nondeterministic","sequence":1}),
        json!({"type":"NonDeterminismError","message":"workflow code produced a different command at sequence 1"}),
        json!({"type":"DurableWorkflow\\Exception\\TransportException",
            "message":"unsupported_payload_codec: workflow payload codec is not supported"}),
    ]
    .into_iter()
    .enumerate()
    {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        register(&app, "replay-worker", json!(["echo"]), json!([])).await;
        let started = start(&app, &format!("replay-blocked-{index}")).await;
        let task = poll(&app, "replay-worker", "workflow").await;
        let prefix = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        let body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"failure":failure});
        let accepted = report(&app, &task, body).await;
        assert_eq!(accepted.0, StatusCode::OK, "{}", accepted.1);
        assert_eq!((accepted.1["recorded"].clone(), accepted.1["next_task_id"].clone()), (json!(true), Value::Null), "{}", accepted.1);
        assert_eq!(poll(&app, "replay-worker", "workflow").await, Value::Null, "no retry task");
        assert_eq!(run_history(&app, &started["workflow_id"], &started["run_id"]).await, prefix);
        let path = format!("/api/workflows/{}/runs/{}/debug", started["workflow_id"].as_str().unwrap(), started["run_id"].as_str().unwrap());
        let (status, debug) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{debug}");
        assert_eq!(debug["latest_workflow_task_failure"]["replay_blocked"], true, "{debug}");
        let summary = run_observation_active_summaries::observe(&app, "default", &started).await;
        assert_eq!(summary["liveness_state"], "workflow_replay_blocked", "{summary}");
    }
}

// Server #1685: a correct worker opens a condition wait, a signal or an
// accepted update arrives, and a drifted deployment (changed condition key or
// predicate) reports that message's task as replay-blocked. Repair restores
// the same task on the same run with its message, as published PHP did, and
// the replacement worker consumes it.
fn condition_wait() -> Value {
    json!({"type":"open_condition_wait","condition_key":"approved",
        "condition_definition_fingerprint":format!("sha256:{}", "a".repeat(64))})
}

fn drifted_replay(task: &Value, reason: &str) -> Value {
    json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
        "failure":{"type":"NonDeterministicReplayError","message":format!("replay failed: {reason} at sequence 1"),
            "reason":reason,"sequence":1}})
}

/// Admits the message that wakes the run's open condition wait and returns
/// its update id, if any.
pub(super) async fn send_message(app: &Router, workflow: &str, consumer: &str) -> Value {
    let (path, wait_for) = if consumer == "update" {
        (format!("/api/workflows/{workflow}/update/set"), json!("accepted"))
    } else {
        (format!("/api/workflows/{workflow}/signal/finish"), Value::Null)
    };
    let (status, receipt) = request(app, "POST", &path,
        json!({"input":envelope(Payload::Array(vec![Payload::Long(7)])),"wait_for":wait_for})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
    receipt["update_id"].clone()
}

pub(super) fn event_count(history: &Value, kind: &str) -> usize {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).count()
}

#[tokio::test]
async fn replay_blocked_message_task_repairs_on_the_same_run_and_delivers_its_message() {
    for (index, (consumer, reason)) in [
        ("signal", "condition_wait_key_mismatch"),
        ("signal", "condition_wait_predicate_mismatch"),
        ("update", "condition_wait_key_mismatch"),
        ("update", "condition_wait_predicate_mismatch"),
    ]
    .into_iter()
    .enumerate()
    {
        let database = TestDatabase::new().await;
        let first = database.open().await.unwrap();
        let app = router(first.clone());
        update_worker(&app, "message-worker").await;
        let workflow = format!("blocked-message-{index}");
        let started = start(&app, &workflow).await;
        let opener = poll(&app, "message-worker", "workflow").await;
        let opened = finish_task(&app, &opener, json!([condition_wait()])).await;
        assert_eq!(opened.0, StatusCode::OK, "{}", opened.1);
        let prefix = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        let update_id = send_message(&app, &workflow, consumer).await;

        let task = poll(&app, "message-worker", "workflow").await;
        assert_eq!(task["run_id"], started["run_id"]);
        if consumer == "update" {
            assert!(update_id.is_string());
            assert_eq!(task["workflow_update_id"], update_id, "{task}");
        } else {
            assert_eq!(task["resume_source_kind"], "workflow_signal", "{task}");
        }
        let blocked = report(&app, &task, drifted_replay(&task, reason)).await;
        assert_eq!(blocked.0, StatusCode::OK, "{}", blocked.1);
        assert_eq!((blocked.1["recorded"].clone(), blocked.1["next_task_id"].clone()), (json!(true), Value::Null), "{}", blocked.1);
        assert_eq!(poll(&app, "message-worker", "workflow").await, Value::Null, "no task while blocked");
        let after_block = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        assert_eq!(&after_block.as_array().unwrap()[..prefix.as_array().unwrap().len()], prefix.as_array().unwrap());
        assert_eq!(event_count(&after_block, "WorkflowFailed") + event_count(&after_block, "UpdateFailed"), 0);
        assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_signal_records WHERE status='received'").await
            + rows(&database, "SELECT COUNT(*) FROM workflow_updates WHERE status='accepted'").await, 1);
        // A fresh process holds the same block.
        drop(app);
        first.close().await;
        let second = database.open().await.unwrap();
        let app = router(second.clone());
        update_worker(&app, "replacement-worker").await;
        assert_eq!(poll(&app, "replacement-worker", "workflow").await, Value::Null);

        let repaired = request(&app, "POST", &format!("/api/workflows/{workflow}/repair"), json!({})).await;
        assert_eq!(repaired.0, StatusCode::OK, "{}", repaired.1);
        assert_eq!(repaired.1["outcome"], "repair_dispatched", "{}", repaired.1);
        assert_eq!(repaired.1["run_id"], started["run_id"]);
        let resumed = poll(&app, "replacement-worker", "workflow").await;
        assert_eq!(resumed["task_id"], task["task_id"], "{resumed}");
        assert_eq!(resumed["run_id"], started["run_id"]);
        assert_eq!(resumed["workflow_task_attempt"], 2);
        assert_eq!(resumed["workflow_update_id"], task["workflow_update_id"]);
        assert_eq!(resumed["resume_source_kind"], task["resume_source_kind"]);
        assert_eq!(report(&app, &task, drifted_replay(&task, reason)).await.0, StatusCode::CONFLICT, "stale lease");
        let commands = if consumer == "update" {
            json!([{"type":"complete_update","update_id":update_id,"result":envelope(Payload::String("acknowledged".into()))}])
        } else {
            json!([{"type":"complete_workflow","result":envelope(Payload::String("approved".into()))}])
        };
        let consumed = finish_task(&app, &resumed, commands).await;
        assert_eq!(consumed.0, StatusCode::OK, "{}", consumed.1);
        assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_signal_records WHERE status='received'").await, 0);
        assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_updates WHERE status='accepted'").await, 0);
        let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        assert_eq!(&history.as_array().unwrap()[..after_block.as_array().unwrap().len()], after_block.as_array().unwrap());
        assert_eq!(event_count(&history, "RepairRequested"), 1);
        assert_eq!(event_count(&history, "WorkflowFailed") + event_count(&history, "UpdateFailed"), 0);
        if consumer == "update" {
            assert_eq!(event_count(&history, "UpdateCompleted"), 1, "{history}");
            assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_runs WHERE status IN ('pending','running','waiting')").await, 1);
        } else {
            assert_eq!(event_count(&history, "WorkflowCompleted"), 1, "{history}");
        }
        assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE status='failed'").await, 0);
        second.close().await;
        database.remove().await;
    }
}

pub(super) async fn unsafe_poll(app: &Router, kind: &str) -> Value {
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id":"unsafe-worker","task_queue":"test","timeout_seconds":0}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// A worker with the run's cancellation, `finish` and the activity type.
pub(super) async fn repair_worker(app: &Router) {
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({
        "worker_id":"unsafe-worker","task_queue":"test","runtime":"php","capabilities":["cooperative_cancellation","workflow_updates"],
        "supported_workflow_types":["echo"],"supported_activity_types":["activity-echo"],
        "workflow_command_contracts":{"echo":{"signals":["finish"],"signal_contracts":[{"name":"finish","parameters":[
            {"name":"value","type":"int","required":true,"variadic":false,"default_available":false,"allows_null":false}]}],
            "updates":["set"],"update_validators":[],"update_contracts":[{"name":"set","parameters":[
            {"name":"value","type":"int","required":true,"variadic":false,"default_available":false,"allows_null":false}]}]}}}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

pub(super) async fn repair(app: &Router, workflow: &str) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/workflows/{workflow}/repair"), json!({})).await
}

/// Reports the run's leased task as replay blocked.
pub(super) async fn block(app: &Router, task: &Value) {
    let blocked = report(app, task, drifted_replay(task, "condition_wait_key_mismatch")).await;
    assert_eq!((blocked.0, blocked.1["recorded"].clone()), (StatusCode::OK, json!(true)), "{}", blocked.1);
}

/// The workflow's ready and leased workflow tasks.
pub(super) async fn open_tasks(app: &Router, workflow: &str) -> usize {
    let (status, debug) = request(app, "GET", &format!("/api/workflows/{workflow}/debug"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{debug}");
    debug["pending_workflow_tasks"].as_array().unwrap().iter()
        .filter(|task| matches!(task["status"].as_str(), Some("ready" | "leased"))).count()
}

pub(super) async fn blocked_tasks(database: &TestDatabase, app: &Router, workflow: &str) -> bool {
    summaries_settled(database).await;
    let (status, debug) = request(app, "GET", &format!("/api/workflows/{workflow}/debug"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{debug}");
    debug["execution"]["liveness_state"] == "workflow_replay_blocked"
}

pub(super) async fn wait_for_event(app: &Router, started: &Value, kind: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while event_count(&run_history(app, &started["workflow_id"], &started["run_id"]).await, kind) == 0 {
        assert!(tokio::time::Instant::now() < deadline, "no {kind}");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

pub(super) fn timed_wait(seconds: i64) -> Value {
    let mut wait = condition_wait();
    wait["timeout_seconds"] = json!(seconds);
    wait
}

/// A timer beside the wait. A wait's own time limit would wait for the message
/// that arrived before it (Server #2109).
fn timer(seconds: i64) -> Value {
    json!({"type":"start_timer","delay_seconds":seconds})
}

pub(super) fn completes_run() -> Value {
    json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])
}

// Server #2057: open work that isn't a workflow task doesn't stop a repair.
// The work goes on, and its outcome reaches the repaired run.
#[tokio::test]
async fn a_blocked_run_is_repaired_beside_its_pending_timer_and_running_activity() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    repair_worker(&app).await;
    let started = start(&app, "beside-open-work").await;
    let opener = unsafe_poll(&app, "workflow").await;
    let opened = finish_task(&app, &opener,
        json!([{"type":"schedule_activity","activity_type":"activity-echo","arguments":envelope(Payload::Array(vec![]))}, timer(4), condition_wait()])).await;
    assert_eq!(opened.0, StatusCode::OK, "{}", opened.1);
    let activity = unsafe_poll(&app, "activity").await;
    assert!(activity["task_id"].is_string(), "{activity}");
    send_message(&app, "beside-open-work", "signal").await;
    let task = unsafe_poll(&app, "workflow").await;
    block(&app, &task).await;
    let repaired = repair(&app, "beside-open-work").await;
    assert_eq!((repaired.0, &repaired.1["outcome"]), (StatusCode::OK, &json!("repair_dispatched")), "{}", repaired.1);
    assert_eq!(open_tasks(&app, "beside-open-work").await, 1);
    // The timer fires while the repaired task waits for a worker.
    wait_for_event(&app, &started, "TimerFired").await;
    redrive::complete_activity(&app, &activity).await;
    let resumed = unsafe_poll(&app, "workflow").await;
    assert_eq!((&resumed["task_id"], &resumed["workflow_signal_id"]), (&task["task_id"], &task["workflow_signal_id"]), "{resumed}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!((event_count(&history, "TimerFired"), event_count(&history, "ActivityCompleted")), (1, 1), "{history}");
    let finished = finish_task(&app, &resumed, completes_run()).await;
    assert_eq!((finished.0, &finished.1["run_status"]), (StatusCode::OK, &json!("completed")), "{}", finished.1);
    assert_eq!(unsafe_poll(&app, "workflow").await, Value::Null);
    runtime.close().await;
    database.remove().await;
}

// The timer that fires first leaves its own workflow task. The repair then
// names that task and changes nothing. When that task is blocked as well, one
// repair frees the run.
#[tokio::test]
async fn a_repair_names_the_open_workflow_task_that_continues_the_run() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    repair_worker(&app).await;
    let started = start(&app, "woken-by-timer").await;
    let opener = unsafe_poll(&app, "workflow").await;
    assert_eq!(finish_task(&app, &opener, json!([timer(2), condition_wait()])).await.0, StatusCode::OK);
    send_message(&app, "woken-by-timer", "signal").await;
    let first = unsafe_poll(&app, "workflow").await;
    block(&app, &first).await;
    wait_for_event(&app, &started, "TimerFired").await;
    let before = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let refused = repair(&app, "woken-by-timer").await;
    assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);
    assert_eq!(refused.1["reason"], "development_workflow_task_repair_active_work_unqualified");
    let woken = unsafe_poll(&app, "workflow").await;
    assert_ne!(woken["task_id"], first["task_id"], "{woken}");
    assert_eq!((&refused.1["blocking_task_id"], &refused.1["blocking_task_status"]), (&woken["task_id"], &json!("ready")), "{}", refused.1);
    assert!(refused.1["message"].as_str().unwrap().contains(woken["task_id"].as_str().unwrap()), "{}", refused.1);
    assert_eq!(run_history(&app, &started["workflow_id"], &started["run_id"]).await, before);
    // The old worker blocks that task too.
    block(&app, &woken).await;
    let repaired = repair(&app, "woken-by-timer").await;
    assert_eq!((repaired.0, &repaired.1["outcome"]), (StatusCode::OK, &json!("repair_dispatched")), "{}", repaired.1);
    assert_eq!(open_tasks(&app, "woken-by-timer").await, 1);
    assert!(!blocked_tasks(&database, &app, "woken-by-timer").await, "one repair is enough for both blocked tasks");
    let resumed = unsafe_poll(&app, "workflow").await;
    let next = finish_task(&app, &resumed, json!([timed_wait(600)])).await;
    assert_eq!(next.0, StatusCode::OK, "{}", next.1);
    assert!(!blocked_tasks(&database, &app, "woken-by-timer").await);
    runtime.close().await;
    database.remove().await;
}

// Server #2063: an update's task doesn't continue the workflow. So it doesn't
// stop a repair while it waits, and when it was blocked too, the update gets a
// new task after the repair. The workflow gets its turn first in both cases.
#[tokio::test]
async fn an_update_does_not_stop_the_repair_of_a_blocked_run_and_is_not_lost_in_it() {
    for update_blocked in [false, true] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        repair_worker(&app).await;
        let started = start(&app, "blocked-with-update").await;
        let opener = unsafe_poll(&app, "workflow").await;
        assert_eq!(finish_task(&app, &opener, json!([timer(2), condition_wait()])).await.0, StatusCode::OK);
        let update = send_message(&app, "blocked-with-update", "update").await;
        if update_blocked {
            let handler = unsafe_poll(&app, "workflow").await;
            assert_eq!(handler["workflow_update_id"], update, "{handler}");
            block(&app, &handler).await;
        }
        wait_for_event(&app, &started, "TimerFired").await;
        let turn = unsafe_poll(&app, "workflow").await;
        assert!(turn["task_id"].is_string() && !turn["workflow_update_id"].is_string(), "the workflow's turn goes before the update: {turn}");
        block(&app, &turn).await;
        let repaired = repair(&app, "blocked-with-update").await;
        assert_eq!((repaired.0, &repaired.1["outcome"]), (StatusCode::OK, &json!("repair_dispatched")), "{update_blocked}: {}", repaired.1);
        // An update's task that isn't blocked stays open beside the repaired
        // one. A blocked one is retired, and the update gets a new task after
        // the workflow's turn.
        assert_eq!(open_tasks(&app, "blocked-with-update").await, if update_blocked { 1 } else { 2 }, "{update_blocked}");
        let resumed = unsafe_poll(&app, "workflow").await;
        assert_eq!(resumed["task_id"], turn["task_id"], "{update_blocked}: {resumed}");
        let next = finish_task(&app, &resumed, json!([timed_wait(600)])).await;
        assert_eq!(next.0, StatusCode::OK, "{}", next.1);
        let handler = unsafe_poll(&app, "workflow").await;
        assert_eq!(handler["workflow_update_id"], update, "{update_blocked}: {handler}");
        let done = finish_task(&app, &handler, json!([{"type":"complete_update","update_id":update,"result":envelope(Payload::Null)}])).await;
        assert_eq!(done.0, StatusCode::OK, "{}", done.1);
        let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        assert_eq!((event_count(&history, "TimerFired"), event_count(&history, "UpdateCompleted")), (1, 1), "{history}");
        runtime.close().await;
        database.remove().await;
    }
}

// A signal that comes while the run is blocked gets its own task, and that one
// can be blocked too. One repair leaves one open task, as in a run that was
// never blocked, and the signals still arrive once each and in order.
#[tokio::test]
async fn one_repair_leaves_one_open_task_and_loses_no_signal() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let signal = async || {
        let (status, receipt) = request(&app, "POST", "/api/workflows/blocked-twice/signal/finish",
            json!({"input":envelope(Payload::Array(vec![Payload::Long(7)]))})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
        assert!(receipt["command_id"].is_string(), "{receipt}");
        receipt["command_id"].clone()
    };
    repair_worker(&app).await;
    let started = start(&app, "blocked-twice").await;
    let opener = unsafe_poll(&app, "workflow").await;
    block(&app, &opener).await;
    let first = signal().await;
    let turn = unsafe_poll(&app, "workflow").await;
    assert_eq!(turn["workflow_command_id"], first, "{turn}");
    block(&app, &turn).await;
    let second = signal().await;
    let turn = unsafe_poll(&app, "workflow").await;
    block(&app, &turn).await;
    let repaired = repair(&app, "blocked-twice").await;
    assert_eq!((repaired.0, &repaired.1["outcome"]), (StatusCode::OK, &json!("repair_dispatched")), "{}", repaired.1);
    assert_eq!(open_tasks(&app, "blocked-twice").await, 1);
    assert!(!blocked_tasks(&database, &app, "blocked-twice").await, "no task is left blocked");
    let resumed = unsafe_poll(&app, "workflow").await;
    assert_eq!(resumed["task_id"], opener["task_id"], "{resumed}");
    assert_eq!(finish_task(&app, &resumed, json!([condition_wait()])).await.0, StatusCode::OK);
    for sent in [&first, &second] {
        let turn = unsafe_poll(&app, "workflow").await;
        assert_eq!(&turn["workflow_command_id"], sent, "{turn}");
        assert_eq!(open_tasks(&app, "blocked-twice").await, 1);
        let last = sent == &second;
        let finished = finish_task(&app, &turn, if last { completes_run() } else { json!([condition_wait()]) }).await;
        assert_eq!((finished.0, finished.1["run_status"] == "completed"), (StatusCode::OK, last), "{}", finished.1);
    }
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!((event_count(&history, "SignalReceived"), event_count(&history, "RepairRequested")), (2, 1), "{history}");
    runtime.close().await;
    database.remove().await;
}

// Server #2060: the repaired task carries a cancellation that wasn't
// delivered yet, and one that was goes on with its cleanup. The cleanup
// deadline is the request's.
#[tokio::test]
async fn a_blocked_run_is_repaired_with_its_requested_cancellation() {
    for delivered in [false, true] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        repair_worker(&app).await;
        let started = start(&app, "cancelled-and-blocked").await;
        let opener = unsafe_poll(&app, "workflow").await;
        assert_eq!(finish_task(&app, &opener, json!([timed_wait(600)])).await.0, StatusCode::OK);
        let requested = request(&app, "POST", "/api/workflows/cancelled-and-blocked/request-cancellation",
            json!({"reason":"stop","cleanup_timeout_seconds":300})).await;
        assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
        let mut task = unsafe_poll(&app, "workflow").await;
        let request_of = task["cancellation_request"].clone();
        assert!(request_of["cleanup_deadline_at"].is_string(), "{task}");
        let clean = json!([{"type":"schedule_activity","activity_type":"activity-echo","arguments":envelope(Payload::Array(vec![]))}]);
        let deliver = async |task: &Value| {
            let answer = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap()),
                json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
                    "request_id":request_of["request_id"],"sequence":1,"call_kind":"condition"}), "1.20").await;
            assert_eq!((answer.0, &answer.1["delivered"]), (StatusCode::OK, &json!(true)), "{}", answer.1);
        };
        if delivered {
            deliver(&task).await;
            assert_eq!(finish_task(&app, &task, clean.clone()).await.0, StatusCode::OK);
            redrive::complete_activity(&app, &unsafe_poll(&app, "activity").await).await;
            task = unsafe_poll(&app, "workflow").await;
        }
        block(&app, &task).await;
        let repaired = repair(&app, "cancelled-and-blocked").await;
        assert_eq!((repaired.0, &repaired.1["outcome"]), (StatusCode::OK, &json!("repair_dispatched")), "{}", repaired.1);
        assert_eq!(open_tasks(&app, "cancelled-and-blocked").await, 1);
        let resumed = unsafe_poll(&app, "workflow").await;
        assert_eq!(resumed["task_id"], task["task_id"], "{resumed}");
        for field in ["request_id", "requested_at", "cleanup_deadline_at"] {
            assert_eq!(resumed["cancellation_request"][field], request_of[field], "{field}: {resumed}");
        }
        assert_eq!(resumed["cancellation_request"]["delivered_at"].is_string(), delivered, "{resumed}");
        if !delivered {
            deliver(&resumed).await;
            assert_eq!(finish_task(&app, &resumed, clean).await.0, StatusCode::OK);
            redrive::complete_activity(&app, &unsafe_poll(&app, "activity").await).await;
        }
        let last = if delivered { resumed } else { unsafe_poll(&app, "workflow").await };
        let finished = finish_task(&app, &last, completes_run()).await;
        assert_eq!((finished.0, &finished.1["run_status"]), (StatusCode::OK, &json!("cancelled")), "{}", finished.1);
        let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        assert_eq!((event_count(&history, "CooperativeCancellationDelivered"), event_count(&history, "ActivityCompleted")), (1, 1), "{history}");
        runtime.close().await;
        database.remove().await;
    }
}

// Two Servers race the timer against the repair. If the timer commits first,
// its task continues the run and the repair changes nothing. If the repair
// does, the blocked task is ready again. Either way only one worker holds the
// run at a time, and the run completes.
#[tokio::test]
async fn a_timer_that_fires_during_a_repair_leaves_one_turn_at_a_time() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let second = database.open().await.unwrap();
    let a = router(first.clone());
    let b = router(second.clone());
    repair_worker(&a).await;
    let mut outcomes = std::collections::BTreeSet::new();
    for round in 0..12_u64 {
        let workflow = format!("race-{round}");
        let started = start(&a, &workflow).await;
        let opener = unsafe_poll(&a, "workflow").await;
        let opened = finish_task(&a, &opener, json!([timer(1), condition_wait()])).await;
        assert_eq!(opened.0, StatusCode::OK, "{}", opened.1);
        let due = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        send_message(&a, &workflow, "signal").await;
        let task = unsafe_poll(&a, "workflow").await;
        assert_eq!(task["run_id"], started["run_id"], "{task}");
        block(&a, &task).await;
        // From well before the timer is due to well after it.
        tokio::time::sleep_until(due - std::time::Duration::from_millis(200) + std::time::Duration::from_millis(30 * round)).await;
        let answer = repair(if round % 2 == 0 { &a } else { &b }, &workflow).await;
        outcomes.insert(answer.0.as_u16());
        wait_for_event(&b, &started, "TimerFired").await;
        let open = open_tasks(&b, &workflow).await;
        if answer.0 == StatusCode::OK {
            assert_eq!(answer.1["outcome"], "repair_dispatched", "round {round}: {}", answer.1);
            assert!((1..=2).contains(&open), "round {round}: {open} open tasks");
        } else {
            assert_eq!(answer.0, StatusCode::UNPROCESSABLE_ENTITY, "round {round}: {}", answer.1);
            assert_eq!(open, 1, "round {round}");
            assert_ne!(answer.1["blocking_task_id"], task["task_id"], "round {round}: {}", answer.1);
        }
        let mut turns = Vec::new();
        loop {
            assert!(turns.len() < 4, "round {round}: {turns:?}");
            // Both nodes ask at once; one of them gets the run.
            let (left, right) = tokio::join!(unsafe_poll(&a, "workflow"), unsafe_poll(&b, "workflow"));
            assert_ne!(left["task_id"].is_string(), right["task_id"].is_string(), "round {round}: {left} {right}");
            let turn = if left["task_id"].is_string() { left } else { right };
            assert_eq!(turn["run_id"], started["run_id"], "{turn}");
            turns.push(turn["task_id"].clone());
            let finished = finish_task(&b, &turn, completes_run()).await;
            assert_eq!(finished.0, StatusCode::OK, "round {round}: {}", finished.1);
            if finished.1["run_status"] == "completed" {
                break;
            }
        }
        assert_eq!(turns.contains(&task["task_id"]), answer.0 == StatusCode::OK, "round {round}: {turns:?}");
        assert_eq!(unsafe_poll(&a, "workflow").await, Value::Null, "round {round}");
    }
    eprintln!("repair answers: {outcomes:?}");
    first.close().await;
    second.close().await;
    database.remove().await;
}
