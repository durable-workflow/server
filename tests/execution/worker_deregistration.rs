use super::*;

impl TestDatabase {
    async fn registration_fault(&self, enabled: bool) {
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                sqlx::raw_sql(if enabled {
                    "CREATE TRIGGER reject_registration BEFORE INSERT ON dw_worker_registration_incarnations BEGIN SELECT RAISE(ABORT,'qualification registration fault'); END"
                } else { "DROP TRIGGER reject_registration" }).execute(&pool).await.unwrap();
                pool.close().await;
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                sqlx::raw_sql(if enabled {
                    "CREATE FUNCTION reject_registration_incarnation() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'qualification registration fault'; END $$; CREATE TRIGGER reject_registration BEFORE INSERT ON dw_worker_registration_incarnations FOR EACH ROW EXECUTE FUNCTION reject_registration_incarnation()"
                } else { "DROP TRIGGER reject_registration ON dw_worker_registration_incarnations; DROP FUNCTION reject_registration_incarnation()" }).execute(&pool).await.unwrap();
                pool.close().await;
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                sqlx::raw_sql(if enabled {
                    "CREATE TRIGGER reject_registration BEFORE INSERT ON dw_worker_registration_incarnations FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT='qualification registration fault'"
                } else { "DROP TRIGGER reject_registration" }).execute(&pool).await.unwrap();
                pool.close().await;
            }
        }
    }
    pub(super) async fn repair_commands(&self, run_id: &str) -> i64 {
        const SQL: &str = "SELECT COUNT(*) FROM workflow_commands WHERE workflow_run_id=$1 AND requested_workflow_run_id=$2 AND resolved_workflow_run_id=$3 AND command_type='repair' AND target_scope='run' AND status='accepted' AND outcome='repair_dispatched' AND payload_codec='avro' AND payload IS NOT NULL AND accepted_at IS NOT NULL AND applied_at IS NOT NULL";
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                let count = sqlx::query_scalar(SQL)
                    .bind(run_id)
                    .bind(run_id)
                    .bind(run_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                count
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                let count = sqlx::query_scalar(SQL)
                    .bind(run_id)
                    .bind(run_id)
                    .bind(run_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pool.close().await;
                count
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                let count=sqlx::query_scalar("SELECT COUNT(*) FROM workflow_commands WHERE workflow_run_id=? AND requested_workflow_run_id=? AND resolved_workflow_run_id=? AND command_type='repair' AND target_scope='run' AND status='accepted' AND outcome='repair_dispatched' AND payload_codec='avro' AND payload IS NOT NULL AND accepted_at IS NOT NULL AND applied_at IS NOT NULL")
                    .bind(run_id).bind(run_id).bind(run_id).fetch_one(&pool).await.unwrap();
                pool.close().await;
                count
            }
        }
    }
    async fn receipt_fault(&self, enabled: bool) {
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                sqlx::raw_sql(if enabled {
                    "CREATE TRIGGER reject_shutdown BEFORE UPDATE ON dw_worker_registration_incarnations WHEN NEW.status='deregistered' BEGIN SELECT RAISE(ABORT,'qualification receipt fault'); END"
                } else {"DROP TRIGGER reject_shutdown"}).execute(&pool).await.unwrap();
                pool.close().await;
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                sqlx::raw_sql(if enabled {
                    "CREATE FUNCTION reject_shutdown_receipt() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.status='deregistered' THEN RAISE EXCEPTION 'qualification receipt fault'; END IF; RETURN NEW; END $$; CREATE TRIGGER reject_shutdown BEFORE UPDATE ON dw_worker_registration_incarnations FOR EACH ROW EXECUTE FUNCTION reject_shutdown_receipt()"
                } else {"DROP TRIGGER reject_shutdown ON dw_worker_registration_incarnations; DROP FUNCTION reject_shutdown_receipt()"}).execute(&pool).await.unwrap();
                pool.close().await;
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                sqlx::raw_sql(if enabled {
                    "CREATE TRIGGER reject_shutdown BEFORE UPDATE ON dw_worker_registration_incarnations FOR EACH ROW BEGIN IF NEW.status='deregistered' THEN SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT='qualification receipt fault'; END IF; END"
                } else {"DROP TRIGGER reject_shutdown"}).execute(&pool).await.unwrap();
                pool.close().await;
            }
        }
    }

    async fn age_receipt(&self, token: &str) {
        const QUERY: &str = "UPDATE dw_worker_registration_incarnations SET finished_at='2000-01-01 00:00:00.000000' WHERE token=$1 AND status='deregistered'";
        match self {
            Self::Sqlite(dir) => {
                let pool = sqlx::SqlitePool::connect(&format!(
                    "sqlite://{}",
                    dir.path().join("runtime.sqlite").display()
                ))
                .await
                .unwrap();
                sqlx::query(QUERY).bind(token).execute(&pool).await.unwrap();
                pool.close().await;
            }
            Self::Postgres { options, .. } => {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                sqlx::query(QUERY).bind(token).execute(&pool).await.unwrap();
                pool.close().await;
            }
            Self::MySql { options, .. } => {
                let pool = sqlx::mysql::MySqlPoolOptions::new()
                    .connect_with(options.as_ref().clone())
                    .await
                    .unwrap();
                sqlx::query("UPDATE dw_worker_registration_incarnations SET finished_at='2000-01-01 00:00:00.000000' WHERE token=? AND status='deregistered'").bind(token).execute(&pool).await.unwrap();
                pool.close().await;
            }
        }
    }
}

pub(super) async fn registration(app: &Router, worker: &str) -> Value {
    let (status,body)=request(app,"POST","/api/worker/register",json!({"worker_id":worker,
        "task_queue":"test","runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

pub(super) async fn deregister(
    app: &Router,
    worker: &str,
    registration: &Value,
) -> (StatusCode, Value) {
    request(
        app,
        "POST",
        &format!("/api/worker/registrations/{worker}/deregister"),
        json!({"registration_token":registration["registration_token"]}),
    )
    .await
}

pub(super) async fn named(
    app: &Router,
    namespace: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let worker = path.starts_with("/api/worker/");
    let (status, _, body) = admission::admission_http(
        app,
        method,
        path,
        worker,
        Some("test-token"),
        Some(if worker { "1.20" } else { "2" }),
        Some(namespace),
        body,
    )
    .await;
    (status, body)
}

#[tokio::test]
async fn live_registration_replacement_releases_original_task_and_preserves_other_namespace() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let worker = "live-worker";
    let initial = registration(&app, worker).await;
    let root = start(&app, "live-original").await;
    let task = poll(&app, worker, "workflow").await;
    assert_eq!(task["workflow_task_attempt"], 1);
    assert_eq!(
        request(
            &app,
            "POST",
            "/api/namespaces",
            json!({"name":"alpha","retention_days":30})
        )
        .await
        .0,
        StatusCode::CREATED
    );
    let alpha = named(&app,"alpha","POST","/api/worker/register",json!({"worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[]})).await;
    assert_eq!(alpha.0, StatusCode::CREATED);
    let alpha_root = named(&app,"alpha","POST","/api/workflows",json!({"workflow_id":"alpha-live-original","workflow_type":"echo","task_queue":"test","input":envelope(Payload::Array(vec![Payload::Long(9007199254740993)]))})).await;
    assert_eq!(alpha_root.0, StatusCode::CREATED);
    let alpha_task = named(
        &app,
        "alpha",
        "POST",
        "/api/worker/workflow-tasks/poll",
        json!({"worker_id":worker,"task_queue":"test","timeout_seconds":0}),
    )
    .await
    .1["task"]
        .clone();
    assert_eq!(alpha_task["workflow_task_attempt"], 1);
    let before = run_history(&app, &root["workflow_id"], &root["run_id"]).await;
    let current = registration(&app, worker).await;
    assert_ne!(current["registration_token"], initial["registration_token"]);
    let repaired = run_history(&app, &root["workflow_id"], &root["run_id"]).await;
    assert_eq!(
        repaired, before,
        "registration release does not append repair history"
    );
    assert_eq!(
        database
            .repair_commands(root["run_id"].as_str().unwrap())
            .await,
        0
    );
    let lost = deregister(&app, worker, &initial).await;
    assert_eq!(lost.0, StatusCode::CONFLICT);
    assert_eq!(lost.1["reason"], "worker_registration_lost_authority");
    assert_eq!(lost.1["retryable"], false);
    let commands =
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}]);
    let stale = finish_task(&app, &task, commands.clone()).await;
    assert_eq!(stale.0, StatusCode::CONFLICT);
    assert_eq!(stale.1["reason"], "task_not_leased");
    assert_eq!(
        run_history(&app, &root["workflow_id"], &root["run_id"]).await,
        repaired
    );
    runtime.close().await;
    drop(app);
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let recovered = poll(&app, worker, "workflow").await;
    assert_eq!(recovered["task_id"], task["task_id"]);
    assert_eq!(recovered["run_id"], task["run_id"]);
    assert_eq!(recovered["workflow_task_attempt"], 2);
    let stale = finish_task(&app, &task, commands.clone()).await;
    assert_eq!(stale.0, StatusCode::CONFLICT);
    assert_eq!(stale.1["reason"], "workflow_task_attempt_mismatch");
    assert_eq!(stale.1["task_id"], task["task_id"]);
    assert_eq!(stale.1["workflow_task_attempt"], 1);
    assert_eq!(
        run_history(&app, &root["workflow_id"], &root["run_id"]).await,
        repaired
    );
    assert_eq!(
        finish_task(&app, &recovered, commands.clone()).await.0,
        StatusCode::OK
    );
    // The same worker ID in another namespace retains its original live attempt.
    let alpha_completion = named(
        &app,
        "alpha",
        "POST",
        &format!(
            "/api/worker/workflow-tasks/{}/complete",
            alpha_task["task_id"].as_str().unwrap()
        ),
        completion(&alpha_task, commands),
    )
    .await;
    assert_eq!(alpha_completion.0, StatusCode::OK, "{}", alpha_completion.1);
    assert_eq!(
        database
            .repair_commands(alpha_root.1["run_id"].as_str().unwrap())
            .await,
        0
    );
    let events = run_history(&app, &root["workflow_id"], &root["run_id"]).await;
    assert_eq!(events[2]["payload"]["task"]["attempt_count"], 2);
    assert_eq!(events[2]["payload"]["task"]["repair_count"], 0);
    assert!(poll(&app, worker, "workflow").await.is_null());
    assert_eq!(deregister(&app, worker, &current).await.0, StatusCode::OK);
    runtime.close().await;
    drop(app);
    database.remove().await;
}

#[tokio::test]
async fn replacement_token_write_failure_restores_original_live_attempt_and_authority() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let worker = "replacement-rollback-worker";
    let initial = registration(&app, worker).await;
    let root = start(&app, "replacement-rollback-original").await;
    let task = poll(&app, worker, "workflow").await;
    let before = run_history(&app, &root["workflow_id"], &root["run_id"]).await;
    database.registration_fault(true).await;
    let failed = request(&app,"POST","/api/worker/register",json!({"worker_id":worker,"task_queue":"replacement-queue","runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[]})).await;
    assert_eq!(failed.0, StatusCode::SERVICE_UNAVAILABLE, "{}", failed.1);
    assert_eq!(failed.1["reason"], "storage_unavailable");
    assert_eq!(
        run_history(&app, &root["workflow_id"], &root["run_id"]).await,
        before
    );
    assert_eq!(
        database
            .repair_commands(root["run_id"].as_str().unwrap())
            .await,
        0
    );
    database.registration_fault(false).await;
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
    let events = run_history(&app, &root["workflow_id"], &root["run_id"]).await;
    assert_eq!(events.as_array().unwrap().len(), 3);
    assert_eq!(events[2]["payload"]["task"]["repair_count"], 0);
    let receipt = deregister(&app, worker, &initial).await;
    assert_eq!(receipt.0, StatusCode::OK, "{}", receipt.1);
    assert_eq!(receipt.1["recovered_workflow_task_count"], 0);
    runtime.close().await;
    drop(app);
    database.remove().await;
}

#[tokio::test]
async fn completed_receipt_survives_restart_and_preserves_replacement_original_lease() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let worker = "fenced-worker";
    let original = registration(&app, worker).await;
    let root = start(&app, "fenced-original").await;
    let task = poll(&app, worker, "workflow").await;
    let history_path = format!(
        "/api/workflows/fenced-original/runs/{}/history",
        root["run_id"].as_str().unwrap()
    );
    let unknown = deregister(
        &app,
        worker,
        &json!({"registration_token":"00000000000000000000000000000000"}),
    )
    .await;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND);
    assert_eq!(unknown.1["reason"], "worker_registration_token_not_found");
    let receipt = deregister(&app, worker, &original).await;
    assert_eq!(receipt.0, StatusCode::OK, "{}", receipt.1);
    assert_eq!(receipt.1["recovered_workflow_task_count"], 1);
    let stale = finish_task(
        &app,
        &task,
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}]),
    )
    .await;
    assert_eq!(stale.0, StatusCode::CONFLICT);
    assert_eq!(stale.1["reason"], "task_not_leased");
    assert_eq!(stale.1["task_id"], task["task_id"]);
    assert_eq!(
        stale.1["workflow_task_attempt"],
        task["workflow_task_attempt"]
    );
    let replacement = registration(&app, worker).await;
    let latest = registration(&app, worker).await;
    let history = request(&app, "GET", &history_path, Value::Null).await.1;
    let superseded = deregister(&app, worker, &replacement).await;
    assert_eq!(superseded.0, StatusCode::CONFLICT);
    assert_eq!(superseded.1["reason"], "worker_registration_lost_authority");
    assert_eq!(superseded.1["retryable"], false);
    let latest_task = poll(&app, worker, "workflow").await;
    assert_eq!(latest_task["task_id"], task["task_id"]);
    assert_eq!(latest_task["workflow_task_attempt"], 2);
    runtime.close().await;
    drop(app);
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    assert_eq!(
        untimed(deregister(&app, worker, &original).await),
        untimed(receipt.clone()),
        "replay completed token before inspecting replacement"
    );
    assert_eq!(
        request(&app, "GET", &history_path, Value::Null).await.1,
        history
    );
    assert_eq!(
        request(
            &app,
            "POST",
            "/api/worker/heartbeat",
            json!({"worker_id":worker})
        )
        .await
        .0,
        StatusCode::OK
    );
    let stale = finish_task(
        &app,
        &task,
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}]),
    )
    .await;
    assert_eq!(stale.0, StatusCode::CONFLICT);
    assert_eq!(stale.1["reason"], "workflow_task_attempt_mismatch");
    assert_eq!(
        request(&app, "GET", &history_path, Value::Null).await.1,
        history
    );
    assert_eq!(
        deregister(&app, worker, &latest).await.1["recovered_workflow_task_count"],
        1
    );
    registration(&app, "recovery-worker").await;
    let recovered = poll(&app, "recovery-worker", "workflow").await;
    assert_eq!(recovered["task_id"], task["task_id"]);
    assert_eq!(recovered["run_id"], task["run_id"]);
    assert_eq!(recovered["workflow_task_attempt"], 3);
    assert_eq!(
        finish_task(
            &app,
            &recovered,
            json!([{"type":"complete_workflow","result":envelope(Payload::Long(9007199254740993))}])
        )
        .await
        .0,
        StatusCode::OK
    );
    let events = run_history(&app, &root["workflow_id"], &root["run_id"]).await;
    let events = events.as_array().unwrap();
    assert_eq!(
        events
            .iter()
            .map(|event| event["event_type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "StartAccepted",
            "WorkflowStarted",
            "RepairRequested",
            "RepairRequested",
            "WorkflowCompleted"
        ]
    );
    for event in &events[2..4] {
        assert_eq!(event["payload"]["task_id"], task["task_id"]);
        assert_eq!(event["payload"]["command_type"], "repair");
        assert_eq!(event["payload"]["outcome"], "repair_dispatched");
        assert_eq!(event["payload"]["task"]["status"], "ready");
        assert_eq!(event["payload"]["command"]["status"], "accepted");
    }
    assert_eq!(events[4]["payload"]["task"]["attempt_count"], 3);
    assert_eq!(events[4]["payload"]["task"]["repair_count"], 2);
    assert_eq!(
        database
            .repair_commands(root["run_id"].as_str().unwrap())
            .await,
        2,
        "both accepted repair commands are durably stored against the original run"
    );
    assert!(poll(&app, "recovery-worker", "workflow").await.is_null());
    runtime.close().await;
    drop(app);
    database.remove().await;
}

#[tokio::test]
async fn fenced_shutdown_is_namespace_scoped_and_requires_worker_role_before_protocol() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let legacy = router(runtime.clone());
    assert_eq!(
        request(
            &legacy,
            "POST",
            "/api/namespaces",
            json!({"name":"alpha","retention_days":30})
        )
        .await
        .0,
        StatusCode::CREATED
    );
    let original = registration(&legacy, "scoped-worker").await;
    let root = start(&legacy, "scoped-original").await;
    let task = poll(&legacy, "scoped-worker", "workflow").await;
    let path = "/api/worker/registrations/scoped-worker/deregister";
    let body = json!({"registration_token":original["registration_token"]});
    let alpha=named(&legacy,"alpha","POST","/api/worker/register",json!({"worker_id":"scoped-worker",
        "task_queue":"test","runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[]})).await;
    assert_eq!(alpha.0, StatusCode::CREATED);
    let alpha_root=named(&legacy,"alpha","POST","/api/workflows",json!({"workflow_id":"alpha-original",
        "workflow_type":"echo","task_queue":"test","input":envelope(Payload::Array(vec![Payload::Long(9007199254740993)]))})).await;
    assert_eq!(alpha_root.0, StatusCode::CREATED);
    let alpha_task = named(
        &legacy,
        "alpha",
        "POST",
        "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"scoped-worker","task_queue":"test","timeout_seconds":0}),
    )
    .await
    .1["task"]
        .clone();
    let alpha_history = format!(
        "/api/workflows/alpha-original/runs/{}/history",
        alpha_root.1["run_id"].as_str().unwrap()
    );
    let alpha_before = named(&legacy, "alpha", "GET", &alpha_history, Value::Null)
        .await
        .1;
    let app = router(runtime.clone().with_role_tokens(
        Some("worker-token".into()),
        Some("operator-token".into()),
        Some("admin-token".into()),
    ));
    for token in ["test-token", "operator-token", "admin-token"] {
        let refusal = admission::admission_http(
            &app,
            "POST",
            path,
            true,
            Some(token),
            Some("999"),
            Some("ghost"),
            body.clone(),
        )
        .await;
        assert_eq!(refusal.0, StatusCode::FORBIDDEN);
        assert_eq!(refusal.2["reason"], "forbidden");
    }
    let foreign = admission::admission_http(
        &app,
        "POST",
        path,
        true,
        Some("worker-token"),
        Some("1.20"),
        Some("alpha"),
        body.clone(),
    )
    .await;
    assert_eq!(foreign.0, StatusCode::NOT_FOUND);
    assert_eq!(foreign.2["reason"], "worker_registration_token_not_found");
    let wrong_worker = admission::admission_http(
        &app,
        "POST",
        "/api/worker/registrations/other-worker/deregister",
        true,
        Some("worker-token"),
        Some("1.20"),
        Some("default"),
        body.clone(),
    )
    .await;
    assert_eq!(wrong_worker.0, StatusCode::NOT_FOUND);
    assert_eq!(
        wrong_worker.2["reason"],
        "worker_registration_token_not_found"
    );
    assert_eq!(
        run_history(&legacy, &root["workflow_id"], &root["run_id"])
            .await
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let receipt = admission::admission_http(
        &app,
        "POST",
        path,
        true,
        Some("worker-token"),
        Some("1.20"),
        Some("default"),
        body,
    )
    .await;
    assert_eq!(receipt.0, StatusCode::OK, "{}", receipt.2);
    assert_eq!(receipt.2["recovered_workflow_task_count"], 1);
    assert_eq!(
        named(&legacy, "alpha", "GET", &alpha_history, Value::Null)
            .await
            .1,
        alpha_before
    );
    assert_eq!(
        named(
            &legacy,
            "alpha",
            "POST",
            "/api/worker/heartbeat",
            json!({"worker_id":"scoped-worker"})
        )
        .await
        .0,
        StatusCode::OK
    );
    let alpha_receipt = admission::admission_http(
        &app,
        "POST",
        path,
        true,
        Some("worker-token"),
        Some("1.20"),
        Some("alpha"),
        json!({"registration_token":alpha.1["registration_token"]}),
    )
    .await;
    assert_eq!(alpha_receipt.0, StatusCode::OK, "{}", alpha_receipt.2);
    assert_eq!(alpha_receipt.2["recovered_workflow_task_count"], 1);
    named(&legacy,"alpha","POST","/api/worker/register",json!({"worker_id":"alpha-recovery",
        "task_queue":"test","runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[]})).await;
    let alpha_recovered = named(
        &legacy,
        "alpha",
        "POST",
        "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"alpha-recovery","task_queue":"test","timeout_seconds":0}),
    )
    .await
    .1["task"]
        .clone();
    assert_eq!(alpha_recovered["task_id"], alpha_task["task_id"]);
    assert_eq!(alpha_recovered["workflow_task_attempt"], 2);
    registration(&legacy, "scoped-recovery").await;
    let recovered = poll(&legacy, "scoped-recovery", "workflow").await;
    assert_eq!(recovered["task_id"], task["task_id"]);
    assert_eq!(recovered["workflow_task_attempt"], 2);
    runtime.close().await;
    drop(app);
    drop(legacy);
    database.remove().await;
}

#[tokio::test]
async fn independent_nodes_commit_one_shutdown_receipt_and_one_original_repair() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let second = database.open().await.unwrap();
    let a = router(first.clone());
    let b = router(second.clone());
    let registration = registration(&a, "concurrent-worker").await;
    let root = start(&a, "concurrent-original").await;
    let task = poll(&a, "concurrent-worker", "workflow").await;
    let (left, right) = tokio::join!(
        deregister(&a, "concurrent-worker", &registration),
        deregister(&b, "concurrent-worker", &registration)
    );
    assert_eq!(left.0, StatusCode::OK, "{}", left.1);
    assert_eq!(untimed(right), untimed(left.clone()));
    assert_eq!(left.1["recovered_workflow_task_count"], 1);
    let history = run_history(&a, &root["workflow_id"], &root["run_id"]).await;
    assert_eq!(history.as_array().unwrap().len(), 3);
    assert_eq!(history[2]["payload"]["task_id"], task["task_id"]);
    assert_eq!(history[2]["payload"]["task"]["repair_count"], 1);
    first.close().await;
    second.close().await;
    drop(a);
    drop(b);
    database.remove().await;
}

#[tokio::test]
async fn receipt_write_failure_rolls_back_original_task_history_worker_and_authority() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let registration = registration(&app, "rollback-worker").await;
    let root = start(&app, "rollback-original").await;
    let task = poll(&app, "rollback-worker", "workflow").await;
    let before = run_history(&app, &root["workflow_id"], &root["run_id"]).await;
    database.receipt_fault(true).await;
    let failed = deregister(&app, "rollback-worker", &registration).await;
    assert_eq!(failed.0, StatusCode::SERVICE_UNAVAILABLE, "{}", failed.1);
    assert_eq!(
        failed.1["reason"], "storage_unavailable",
        "permanent trigger faults are not retryable backpressure"
    );
    assert!(failed.1.get("retryable").is_none());
    assert_eq!(
        run_history(&app, &root["workflow_id"], &root["run_id"]).await,
        before
    );
    assert_eq!(
        database
            .repair_commands(root["run_id"].as_str().unwrap())
            .await,
        0,
        "receipt failure rolls back command rows too"
    );
    assert_eq!(
        request(
            &app,
            "POST",
            "/api/worker/heartbeat",
            json!({"worker_id":"rollback-worker"})
        )
        .await
        .0,
        StatusCode::OK
    );
    database.receipt_fault(false).await;
    // The original attempt can still complete; the failed repair did not
    // clear its lease, increment repairs, or retire its registration token.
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
    let events = run_history(&app, &root["workflow_id"], &root["run_id"]).await;
    assert_eq!(events.as_array().unwrap().len(), 3);
    assert_eq!(events[2]["payload"]["task"]["repair_count"], 0);
    let receipt = deregister(&app, "rollback-worker", &registration).await;
    assert_eq!(receipt.0, StatusCode::OK, "{}", receipt.1);
    assert_eq!(receipt.1["recovered_workflow_task_count"], 0);
    runtime.close().await;
    drop(app);
    database.remove().await;
}

#[tokio::test]
async fn expired_receipt_refuses_then_bounded_cleanup_preserves_newer_original_lease() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let original = registration(&app, "expiry-worker").await;
    assert_eq!(
        deregister(&app, "expiry-worker", &original).await.1["recovered_workflow_task_count"],
        0
    );
    let current = registration(&app, "expiry-worker").await;
    let root = start(&app, "expiry-original").await;
    let task = poll(&app, "expiry-worker", "workflow").await;
    database
        .age_receipt(original["registration_token"].as_str().unwrap())
        .await;
    let before = run_history(&app, &root["workflow_id"], &root["run_id"]).await;
    let expired = deregister(&app, "expiry-worker", &original).await;
    assert_eq!(expired.0, StatusCode::GONE);
    assert_eq!(expired.1["reason"], "worker_registration_receipt_expired");
    assert_eq!(
        expired.1["registration_token"],
        original["registration_token"]
    );
    assert_eq!(expired.1["retryable"], false);
    registration(&app, "cleanup-worker").await;
    let pruned = deregister(&app, "expiry-worker", &original).await;
    assert_eq!(pruned.0, StatusCode::NOT_FOUND);
    assert_eq!(pruned.1["reason"], "worker_registration_token_not_found");
    assert_eq!(
        run_history(&app, &root["workflow_id"], &root["run_id"]).await,
        before
    );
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
    assert_eq!(
        deregister(&app, "expiry-worker", &current).await.0,
        StatusCode::OK
    );
    runtime.close().await;
    drop(app);
    database.remove().await;
}

// Server #2236: a worker's fenced sign-off frees its leased queries and update
// validation tasks at once so an idle worker can claim them without waiting
// for the lease to expire; registering the same worker ID again does the same
// for queries; a late answer from the signed-off or replaced worker is refused.
#[tokio::test]
async fn deregister_and_reregister_release_leased_queries_and_update_validations() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());

    let register_query_and_validator = |worker: &str, queue: &str| {
        let app = app.clone();
        let worker = worker.to_owned();
        let queue = queue.to_owned();
        async move {
            let int_param = json!({"name":"value","type":"int","required":true,"variadic":false,
                "default_available":false,"allows_null":false});
            let (status, body) = request(&app, "POST", "/api/worker/register", json!({
                "worker_id": worker,
                "task_queue": queue,
                "runtime": "python",
                "supported_workflow_types": ["echo"],
                "supported_activity_types": [],
                "capabilities": ["query_tasks", "workflow_updates", "update_validation_tasks"],
                "workflow_command_contracts": {
                    "echo": {
                        "signals": ["finish"],
                        "queries": ["state"],
                        "query_contracts": [{"name": "state", "parameters": [int_param.clone()]}],
                        "updates": ["approve_me"],
                        "update_contracts": [{"name": "approve_me", "parameters": [int_param]}],
                        "update_validators": ["approve_me"],
                    }
                }
            })).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            body
        }
    };

    // 1. Fenced deregister releases a leased query task at once.
    let q_first = register_query_and_validator("dereg-q-1", "test").await;
    let _q_second = register_query_and_validator("dereg-q-2", "test").await;
    let started = start(&app, "dereg-query-run").await;
    let wf_task = poll(&app, "dereg-q-1", "workflow").await;
    assert_eq!(
        finish_task(&app, &wf_task, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await.0,
        StatusCode::OK
    );
    let query_call = {
        let app = app.clone();
        let path = format!("/api/workflows/dereg-query-run/runs/{}/query/state", started["run_id"].as_str().unwrap());
        tokio::spawn(async move {
            request(&app, "POST", &path, json!({"input": envelope(Payload::Array(vec![Payload::Long(1)]))})).await
        })
    };
    let (status, leased) = request(&app, "POST", "/api/worker/query-tasks/poll",
        json!({"worker_id": "dereg-q-1", "task_queue": "test", "timeout_seconds": 5})).await;
    assert_eq!((status, leased["poll_status"].clone()), (StatusCode::OK, json!("leased")), "{leased}");
    let q_id = leased["task"]["query_task_id"].as_str().unwrap().to_owned();
    assert_eq!(leased["task"]["query_task_attempt"], 1, "{leased}");

    assert_eq!(deregister(&app, "dereg-q-1", &q_first).await.0, StatusCode::OK);

    // An idle worker claims the released query immediately (timeout_seconds: 0).
    let (status, taken) = request(&app, "POST", "/api/worker/query-tasks/poll",
        json!({"worker_id": "dereg-q-2", "task_queue": "test", "timeout_seconds": 0})).await;
    assert_eq!((status, taken["poll_status"].clone()), (StatusCode::OK, json!("leased")), "{taken}");
    assert_eq!(taken["task"]["query_task_id"], q_id, "{taken}");
    assert_eq!(taken["task"]["query_task_attempt"], 2, "{taken}");

    // Late answer from the signed-off worker is refused.
    let (status, late) = request(&app, "POST", &format!("/api/worker/query-tasks/{q_id}/complete"), json!({
        "lease_owner": "dereg-q-1",
        "query_task_attempt": 1,
        "registration_token": q_first["registration_token"],
        "result_envelope": envelope(Payload::Long(99)),
    })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{late}");

    // The idle worker completes the query and the caller receives the answer.
    let (status, done) = request(&app, "POST", &format!("/api/worker/query-tasks/{q_id}/complete"), json!({
        "lease_owner": "dereg-q-2",
        "query_task_attempt": 2,
        "result_envelope": envelope(Payload::Long(42)),
    })).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let (q_status, q_answer) = query_call.await.unwrap();
    assert_eq!(q_status, StatusCode::OK, "{q_answer}");

    // 2. Fenced deregister releases a leased update validation task at once.
    let v_first = register_query_and_validator("dereg-v-1", "test").await;
    let _v_second = register_query_and_validator("dereg-v-2", "test").await;
    let update_call = {
        let app = app.clone();
        tokio::spawn(async move {
            request(&app, "POST", "/api/workflows/dereg-query-run/update/approve_me", json!({
                "input": envelope(Payload::Array(vec![Payload::Long(7)])),
                "request_id": "dereg-val-1",
            })).await
        })
    };
    let (status, leased) = request(&app, "POST", "/api/worker/update-validation-tasks/poll",
        json!({"worker_id": "dereg-v-1", "task_queue": "test", "timeout_seconds": 5})).await;
    assert_eq!((status, leased["poll_status"].clone()), (StatusCode::OK, json!("leased")), "{leased}");
    let v_id = leased["task"]["update_validation_task_id"].as_str().unwrap().to_owned();
    assert_eq!(leased["task"]["update_validation_attempt"], 1, "{leased}");

    assert_eq!(deregister(&app, "dereg-v-1", &v_first).await.0, StatusCode::OK);

    // An idle worker claims the released validation task immediately.
    let (status, taken) = request(&app, "POST", "/api/worker/update-validation-tasks/poll",
        json!({"worker_id": "dereg-v-2", "task_queue": "test", "timeout_seconds": 0})).await;
    assert_eq!((status, taken["poll_status"].clone()), (StatusCode::OK, json!("leased")), "{taken}");
    assert_eq!(taken["task"]["update_validation_task_id"], v_id, "{taken}");
    assert_eq!(taken["task"]["update_validation_attempt"], 2, "{taken}");

    // Late verdict from the signed-off worker is refused.
    let (status, late) = request(&app, "POST", &format!("/api/worker/update-validation-tasks/{v_id}/approve"), json!({
        "lease_owner": "dereg-v-1",
        "update_validation_attempt": 1,
        "registration_token": v_first["registration_token"],
    })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{late}");

    // The idle worker approves attempt 2 and the update is accepted.
    let (status, done) = request(&app, "POST", &format!("/api/worker/update-validation-tasks/{v_id}/approve"), json!({
        "lease_owner": "dereg-v-2",
        "update_validation_attempt": 2,
    })).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let (u_status, u_answer) = update_call.await.unwrap();
    assert_eq!(u_status, StatusCode::ACCEPTED, "{u_answer}");

    // 3. Re-registering the same worker ID releases its leased query task at once.
    let r_old = register_query_and_validator("rereg-q-1", "rereg-queue").await;
    let _r_peer = register_query_and_validator("rereg-q-2", "rereg-queue").await;
    let (status, started_2) = request(&app, "POST", "/api/workflows", json!({
        "workflow_id": "rereg-query-run",
        "workflow_type": "echo",
        "task_queue": "rereg-queue",
        "input": envelope(Payload::Array(vec![])),
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{started_2}");
    let (status, wf_polled_2) = request(&app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": "rereg-q-1", "task_queue": "rereg-queue", "timeout_seconds": 0})).await;
    assert_eq!(status, StatusCode::OK, "{wf_polled_2}");
    assert_eq!(
        finish_task(&app, &wf_polled_2["task"], json!([{"type":"open_signal_wait","signal_name":"finish"}])).await.0,
        StatusCode::OK
    );
    let query_call_2 = {
        let app = app.clone();
        let path = format!("/api/workflows/rereg-query-run/runs/{}/query/state", started_2["run_id"].as_str().unwrap());
        tokio::spawn(async move {
            request(&app, "POST", &path, json!({"input": envelope(Payload::Array(vec![Payload::Long(2)]))})).await
        })
    };
    let (status, leased) = request(&app, "POST", "/api/worker/query-tasks/poll",
        json!({"worker_id": "rereg-q-1", "task_queue": "rereg-queue", "timeout_seconds": 5})).await;
    assert_eq!((status, leased["poll_status"].clone()), (StatusCode::OK, json!("leased")), "{leased}");
    let q2_id = leased["task"]["query_task_id"].as_str().unwrap().to_owned();
    assert_eq!(leased["task"]["query_task_attempt"], 1, "{leased}");

    // Re-registering the same worker ID frees its leased query at once.
    let r_new = register_query_and_validator("rereg-q-1", "rereg-queue").await;
    assert_ne!(r_old["registration_token"], r_new["registration_token"]);

    let (status, taken) = request(&app, "POST", "/api/worker/query-tasks/poll",
        json!({"worker_id": "rereg-q-2", "task_queue": "rereg-queue", "timeout_seconds": 0})).await;
    assert_eq!((status, taken["poll_status"].clone()), (StatusCode::OK, json!("leased")), "{taken}");
    assert_eq!(taken["task"]["query_task_id"], q2_id, "{taken}");
    assert_eq!(taken["task"]["query_task_attempt"], 2, "{taken}");

    let (status, late) = request(&app, "POST", &format!("/api/worker/query-tasks/{q2_id}/complete"), json!({
        "lease_owner": "rereg-q-1",
        "query_task_attempt": 1,
        "registration_token": r_old["registration_token"],
        "result_envelope": envelope(Payload::Long(99)),
    })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{late}");

    let (status, done) = request(&app, "POST", &format!("/api/worker/query-tasks/{q2_id}/complete"), json!({
        "lease_owner": "rereg-q-2",
        "query_task_attempt": 2,
        "result_envelope": envelope(Payload::Long(84)),
    })).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let (q2_status, q2_answer) = query_call_2.await.unwrap();
    assert_eq!(q2_status, StatusCode::OK, "{q2_answer}");

    runtime.close().await;
    drop(app);
    database.remove().await;
}
