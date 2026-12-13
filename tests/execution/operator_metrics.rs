use super::*;

const METRICS: &str = "/api/system/operator-metrics";
const HEALTH: &str = "/api/system/health";

async fn metrics(app: &Router) -> Value {
    let (status, body) = request(app, "GET", METRICS, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["namespace"], "default");
    body["operator_metrics"].clone()
}

#[tokio::test]
async fn ready_type_coverage_agrees_between_queues_and_operator_metrics() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for (worker, queue, workflows, activities) in [
        ("coverage-active", "coverage", json!(["Echo"]), json!(["Greet"])),
        ("coverage-stale", "coverage", json!(["echo"]), json!([])),
        ("coverage-draining", "coverage", json!([]), json!(["greet"])),
        ("coverage-other", "another-queue", json!(["echo"]), json!(["greet"])),
    ] {
        let (status, body) = request(&app, "POST", "/api/worker/register", json!({
            "worker_id": worker, "task_queue": queue, "runtime": "rust",
            "supported_workflow_types": workflows, "supported_activity_types": activities,
        })).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    database.execute("UPDATE workflow_worker_registrations SET last_heartbeat_at='2000-01-01 00:00:00' WHERE worker_id='coverage-stale'").await;
    database.execute("UPDATE workflow_worker_registrations SET status='draining' WHERE worker_id='coverage-draining'").await;
    for (id, kind, queue) in [
        ("coverage-served", "Echo", "coverage"),
        ("coverage-unserved", "echo", "coverage"),
        ("coverage-delayed", "echo", "coverage"),
        ("coverage-unpolled", "Echo", "without-pollers"),
    ] {
        let (status, body) = request(&app, "POST", "/api/workflows", json!({
            "workflow_id": id, "workflow_type": kind, "task_queue": queue,
            "input": envelope(Payload::Array(vec![])),
        })).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    database.execute("UPDATE workflow_tasks SET available_at='2030-01-01 00:00:00' WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE workflow_instance_id='coverage-delayed')").await;
    for (id, kind) in [("coverage-activity-served", "Greet"), ("coverage-activity-unserved", "greet")] {
        let (status, body) = request(&app, "POST", "/api/activities", json!({
            "activity_id": id, "activity_type": kind, "task_queue": "coverage",
        })).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    let (status, described) = request(&app, "GET", "/api/task-queues/coverage", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    let coverage = &described["stats"]["type_coverage"];
    let expected = json!([
        {"task_queue":"coverage","task_kind":"activity","type":"greet","ready_count":1,"reason":"unsupported_type"},
        {"task_queue":"coverage","task_kind":"workflow","type":"echo","ready_count":1,"reason":"unsupported_type"},
    ]);
    assert_eq!(coverage["by_type"], expected);
    assert_eq!(coverage["unsupported_type_count"], 2);
    assert_eq!(coverage["no_active_poller_count"], 0);
    assert_eq!(coverage["unclassified_count"], 0);
    assert_eq!(coverage["types_truncated"], false);

    let (status, listed) = request(&app, "GET", "/api/task-queues", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let listed = listed["task_queues"].as_array().unwrap().iter()
        .find(|queue| queue["name"] == "coverage").unwrap();
    assert_eq!(&listed["stats"]["type_coverage"], coverage);

    let (status, page) = request(&app, "GET", "/api/workflows?page_size=20", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let by_workflow = |id: &str| page["workflows"].as_array().unwrap().iter()
        .find(|run| run["workflow_id"] == id).unwrap();
    assert_eq!(by_workflow("coverage-unserved")["unsupported_ready_task"],
        json!({"task_queue":"coverage","task_kind":"workflow","type":"echo"}));
    assert_eq!(by_workflow("coverage-activity-unserved")["unsupported_ready_task"],
        json!({"task_queue":"coverage","task_kind":"activity","type":"greet"}));
    for id in ["coverage-served", "coverage-delayed", "coverage-unpolled", "coverage-activity-served"] {
        assert!(by_workflow(id).get("unsupported_ready_task").is_none(), "{id}");
    }

    let all = metrics(&app).await["backlog"]["type_coverage"].clone();
    assert_eq!(all["unsupported_type_count"], 2);
    assert_eq!(all["no_active_poller_count"], 1);
    assert_eq!(&all["by_type"].as_array().unwrap()[..2], expected.as_array().unwrap());
    assert_eq!(all["by_type"][2], json!({
        "task_queue":"without-pollers","task_kind":"workflow","type":"Echo",
        "ready_count":1,"reason":"no_active_pollers",
    }));
}

#[tokio::test]
async fn unserved_pending_activity_is_visible_in_run_describe_and_workflow_list() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "workflow-worker", json!(["echo"]), json!([])).await;
    let started = start(&app, "activity-routing").await;
    let task = poll(&app, "workflow-worker", "workflow").await;
    let command = json!({"type":"schedule_activity","activity_type":"Receipt",
        "queue":"payments","arguments":envelope(Payload::Array(vec![]))});
    let (status, body) = finish_task(&app, &task, json!([command])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let current = "/api/workflows/activity-routing";
    let selected = format!("{current}/runs/{}", started["run_id"].as_str().unwrap());
    let debug = format!("{selected}/debug");
    let described = async |path: &str| {
        let (status, body) = request(&app, "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    };
    let activity_finding = |body: &Value| {
        body["findings"].as_array().and_then(|findings| {
            findings.iter().find(|finding| finding["activity_type"] == "Receipt").cloned()
        })
    };
    let listed = async || {
        let list = described("/api/workflows").await;
        let run = list["workflows"].as_array().unwrap().iter()
            .find(|run| run["workflow_id"] == "activity-routing").unwrap();
        run["unsupported_ready_task"].clone()
    };
    let register_activity = async |worker: &str, types: Value| {
        let (status, body) = request(&app, "POST", "/api/worker/register", json!({
            "worker_id":worker,"task_queue":"payments","runtime":"rust",
            "supported_workflow_types":[], "supported_activity_types":types,
        })).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    };

    let missing = activity_finding(&described(current).await).unwrap();
    assert_eq!(missing["code"], "pending_activity_queue_without_active_pollers");
    assert_eq!(missing["task_queue"], "payments");
    assert!(missing["activity_execution_id"].is_string(), "{missing}");
    assert_eq!(activity_finding(&described(&selected).await), Some(missing.clone()));
    assert_eq!(activity_finding(&described(&debug).await), Some(missing.clone()));
    let summary = json!({"task_queue":"payments","task_kind":"activity","type":"Receipt"});
    let mut unregistered = summary.clone();
    unregistered["reason"] = json!("no_registered_worker");
    assert_eq!(listed().await, unregistered);

    register_activity("wrong-type", json!(["receipt"])).await;
    let unsupported = activity_finding(&described(&selected).await).unwrap();
    assert_eq!(unsupported["code"], "pending_activity_type_unsupported");
    assert_eq!(unsupported["active_workers"][0]["worker_id"], "wrong-type");
    assert_eq!(activity_finding(&described(&debug).await), Some(unsupported));
    assert_eq!(listed().await, summary);

    database.execute("UPDATE workflow_worker_registrations SET last_heartbeat_at='2000-01-01 00:00:00' WHERE worker_id='wrong-type'").await;
    assert_eq!(activity_finding(&described(&selected).await), Some(missing));
    assert_eq!(listed().await, Value::Null);

    let wrong_types = |count, suffix: &str| {
        json!((0..count).map(|number| format!("wrong-{number:02}-{suffix}")).collect::<Vec<_>>())
    };
    register_activity("many-types", wrong_types(30, "named")).await;
    let preview = activity_finding(&described(&selected).await).unwrap();
    let worker = &preview["active_workers"][0];
    assert_eq!(worker["supported_activity_types"].as_array().unwrap().len(), 20);
    assert_eq!(worker["supported_activity_type_count"], 30);
    assert_eq!(worker["supported_activity_types_truncated"], true);

    register_activity("many-types", wrong_types(30, &"x".repeat(160))).await;
    assert_eq!(activity_finding(&described(&selected).await), None,
        "large advertised documents cannot prove the type is unsupported");
    register_activity("many-types", json!(["unrelated"])).await;

    for worker in 0..11 {
        register_activity(&format!("sample-{worker:02}"), json!(["another-type"])).await;
    }
    assert_eq!(activity_finding(&described(&selected).await), None,
        "an incomplete roster cannot prove that no worker supports this type");
    assert_eq!(activity_finding(&described(&debug).await).unwrap()["code"],
        "pending_activity_type_unsupported");
    assert_eq!(listed().await, summary);

    register_activity("matching-type", json!(["Receipt"])).await;
    assert_eq!(activity_finding(&described(current).await), None);
    assert_eq!(activity_finding(&described(&selected).await), None);
    assert_eq!(activity_finding(&described(&debug).await), None);
    assert_eq!(listed().await, Value::Null);

    // The indexed sample is taken before checking heartbeat freshness.
    // A stale active-status roster larger than the sample proves neither
    // that the queue is unstaffed nor that it lacks the exact type.
    database.execute("UPDATE workflow_worker_registrations SET last_heartbeat_at='2000-01-01 00:00:00' WHERE task_queue='payments'").await;
    assert_eq!(activity_finding(&described(&selected).await), None);
    assert_eq!(activity_finding(&described(&debug).await).unwrap()["code"],
        "pending_activity_queue_without_active_pollers");
    register_activity("matching-after-stale", json!(["Receipt"])).await;
    assert_eq!(activity_finding(&described(&selected).await), None);
    assert_eq!(activity_finding(&described(&debug).await), None);
    assert_eq!(listed().await, Value::Null);
}

fn warnings(health: &Value) -> Vec<String> {
    health["health"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|check| check["status"] != "ok")
        .map(|check| check["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn operator_metrics_and_health_count_a_waiting_run_as_published_php_does() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let empty = metrics(&app).await;
    for section in [
        "runs",
        "tasks",
        "activities",
        "backlog",
        "repair",
        "starts",
        "history",
        "command_contracts",
        "projections",
        "schedules",
        "workers",
        "backend",
        "structural_limits",
        "update_wait",
        "repair_policy",
        "matching_role",
        "sticky_execution",
        "worker_sessions",
        "capacity_evidence",
        "runtime_external_payload_cleanup",
    ] {
        assert!(empty[section].is_object(), "{section}");
    }
    assert_eq!(
        [&empty["runs"]["total"], &empty["tasks"]["open"]],
        [&json!(0), &json!(0)]
    );
    let (status, health) = request(&app, "GET", HEALTH, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{health}");
    assert_eq!(
        [
            &health["namespace"],
            &health["retention_mode"],
            &health["retention_days"]
        ],
        [&json!("default"), &json!("bounded"), &json!(30)]
    );
    // PHP 2.x's twelve checks plus Workflow 2.24.0's replay_blocked_runs.
    assert_eq!(health["health"]["checks"].as_array().unwrap().len(), 13);
    assert_eq!(health["health"]["status"], "ok", "{health}");

    // A run started before any worker declared its command contract.
    start(&app, "metrics-run").await;
    let waiting = metrics(&app).await;
    assert_eq!(
        [
            &waiting["runs"]["total"],
            &waiting["runs"]["waiting"],
            &waiting["tasks"]["open"],
            &waiting["tasks"]["ready"],
            &waiting["starts"]["pending_runs"],
            &waiting["starts"]["pending_commands"],
            &waiting["history"]["events"],
            &waiting["command_contracts"]["actionable_backfill_needed_runs"],
            &waiting["backlog"]["tasks_added_last_minute"]
        ],
        [
            &json!(1),
            &json!(1),
            &json!(1),
            &json!(1),
            &json!(1),
            &json!(1),
            &json!(2),
            &json!(1),
            &json!(1)
        ],
        "{waiting}"
    );
    assert_eq!(waiting["tasks"]["dispatch_overdue"], 0);
    assert!(waiting["runs"]["oldest_wait_started_at"].is_string());

    // Past the redispatch window, the unclaimed task is overdue.
    database.execute("UPDATE workflow_tasks SET available_at='2000-01-01 00:00:00',created_at='2000-01-01 00:00:00',last_dispatched_at='2000-01-01 00:00:00',last_dispatch_attempt_at='2000-01-01 00:00:00'").await;
    let overdue = metrics(&app).await;
    assert_eq!(
        [
            &overdue["tasks"]["ready_due"],
            &overdue["tasks"]["dispatch_overdue"],
            &overdue["tasks"]["unhealthy"],
            &overdue["backlog"]["unhealthy_tasks"],
            &overdue["starts"]["ready_tasks"]
        ],
        [&json!(1), &json!(1), &json!(1), &json!(1), &json!(1)],
        "{overdue}"
    );
    assert!(
        overdue["tasks"]["max_dispatch_overdue_age_ms"]
            .as_i64()
            .unwrap()
            > 1_000
    );
    let (status, health) = request(&app, "GET", HEALTH, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["health"]["status"], "warning");
    assert_eq!(
        warnings(&health),
        [
            "command_contract_snapshots",
            "task_transport",
            "routing_health"
        ]
    );
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn operator_routes_are_viewer_readable_and_namespace_scoped() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let legacy = router(runtime.clone());
    namespaces::create(&legacy, "metrics-scope").await;
    start(&legacy, "metrics-default-run").await;
    let (status, scoped) =
        namespaces::scoped(&legacy, "metrics-scope", "GET", METRICS, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{scoped}");
    assert_eq!(
        [
            &scoped["namespace"],
            &scoped["operator_metrics"]["runs"]["total"]
        ],
        [&json!("metrics-scope"), &json!(0)]
    );
    let app = router(runtime.clone().with_role_tokens(
        Some("worker-token".into()),
        Some("operator-token".into()),
        Some("admin-token".into()),
    ).with_viewer_token(Some("viewer-token".into())));
    // Every `GET /api/system/*` is a viewer read (server#1691).
    for path in [METRICS, HEALTH] {
        for (token, allowed) in [
            ("viewer-token", true),
            ("operator-token", true),
            ("worker-token", false),
            ("admin-token", true),
        ] {
            let (status, _, body) = admission::admission_http(
                &app,
                "GET",
                path,
                false,
                Some(token),
                Some("2"),
                Some("default"),
                Value::Null,
            )
            .await;
            assert_eq!(status == StatusCode::OK, allowed, "{path} {token} {body}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_named_namespace_deregisters_only_its_own_worker() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    namespaces::create(&app, "metrics-workers").await;
    for namespace in ["default", "metrics-workers"] {
        let registered = namespaces::scoped(
            &app,
            namespace,
            "POST",
            "/api/worker/register",
            json!({
            "worker_id":"shared-worker","task_queue":"test","runtime":"php",
            "supported_workflow_types":["echo"],"supported_activity_types":[]}),
        )
        .await;
        assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    }
    let removed = namespaces::scoped(
        &app,
        "metrics-workers",
        "DELETE",
        "/api/workers/shared-worker",
        Value::Null,
    )
    .await;
    assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    let gone = namespaces::scoped(
        &app,
        "metrics-workers",
        "GET",
        "/api/workers/shared-worker",
        Value::Null,
    )
    .await;
    assert_eq!(gone.0, StatusCode::NOT_FOUND, "{}", gone.1);
    let kept = namespaces::scoped(
        &app,
        "default",
        "GET",
        "/api/workers/shared-worker",
        Value::Null,
    )
    .await;
    assert_eq!(kept.0, StatusCode::OK, "{}", kept.1);
    runtime.close().await;
    database.remove().await;
}

// Workflow 2.24.0 (#1154): an open run whose workflow task cannot replay is
// counted in operator metrics and warns in health, which stays 200.
#[tokio::test]
async fn a_replay_blocked_run_is_counted_and_warns() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let quiet = metrics(&app).await;
    assert_eq!((quiet["runs"]["replay_blocked"].clone(), quiet["runs"]["oldest_replay_blocked_at"].clone(),
        quiet["runs"]["max_replay_blocked_age_ms"].clone()), (json!(0), Value::Null, json!(0)));
    register(&app, "replay-worker", json!(["echo"]), json!([])).await;
    let started = start(&app, "replay-blocked-metrics").await;
    let task = poll(&app, "replay-worker", "workflow").await;
    let (status, body) = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "failure":{"type":"NonDeterminismError","message":"workflow code produced a different command at sequence 1"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let summary = run_observation_active_summaries::observe(&app, "default", &started).await;
    assert_eq!(summary["liveness_state"], "workflow_replay_blocked", "{summary}");

    let runs = metrics(&app).await["runs"].clone();
    assert_eq!(runs["replay_blocked"], 1, "{runs}");
    assert!(runs["oldest_replay_blocked_at"].is_string(), "{runs}");
    assert!(runs["max_replay_blocked_age_ms"].as_i64().is_some_and(|age| age >= 0), "{runs}");
    let (status, health) = request(&app, "GET", HEALTH, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{health}");
    assert!(warnings(&health).contains(&"replay_blocked_runs".to_owned()), "{health}");
    let check = health["health"]["checks"].as_array().unwrap().iter()
        .find(|check| check["name"] == "replay_blocked_runs").unwrap().clone();
    assert_eq!((check["category"].clone(), check["data"]["replay_blocked_runs"].clone()), (json!("correctness"), json!(1)), "{check}");
    assert_eq!(check["data"]["oldest_replay_blocked_at"], runs["oldest_replay_blocked_at"]);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn repeated_workflow_lease_loss_is_visible_until_the_task_completes() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let workflow = "repeated-lease-loss";
    register(&app, "lease-worker", json!(["echo"]), json!([])).await;
    let started = start(&app, workflow).await;
    let run_id = started["run_id"].as_str().unwrap();

    let mut task = poll(&app, "lease-worker", "workflow").await;
    let task_id = task["task_id"].as_str().unwrap().to_owned();
    for loss in 1..=3 {
        database.execute("UPDATE workflow_tasks SET lease_expires_at='2020-01-02 03:04:05.000000' WHERE task_type='workflow' AND status='leased'").await;
        if loss == 2 {
            task = poll(&app, "lease-worker", "workflow").await;
            assert_eq!(task["task_id"], task_id);
        } else {
            let (status, body) = request(&app, "POST", "/api/system/repair/pass", json!({"respect_throttle": false, "queue": "test"})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["repaired_existing_tasks"], 1, "{body}");
            if loss < 3 {
                task = poll(&app, "lease-worker", "workflow").await;
                assert_eq!(task["task_id"], task_id);
            }
        }
    }

    let path = format!("/api/workflows/{workflow}/runs/{run_id}");
    let (status, described) = request(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    let attention = &described["task_attention"];
    assert_eq!(attention["reason"], "workflow_task_lease_lost", "{attention}");
    assert_eq!(attention["consecutive"], 3);
    assert_eq!(attention["threshold"], 3);
    assert_eq!(attention["workflow_task_id"], task_id);
    assert!(chrono::DateTime::parse_from_rfc3339(attention["last_lease_lost_at"].as_str().unwrap()).is_ok());

    let (status, listed) = request(&app, "GET", "/api/workflows?status=running", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["workflows"][0]["task_attention"], *attention);
    let (status, runs) = request(&app, "GET", &format!("/api/workflows/{workflow}/runs"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{runs}");
    assert_eq!(runs["runs"][0]["task_attention"], *attention);
    let (status, observed) = request(&app, "GET", &format!("{path}/observation"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{observed}");
    assert_eq!(observed["task_attention"], *attention);

    let active = metrics(&app).await;
    assert_eq!(active["runs"]["task_attention"], 1);
    assert_eq!(active["tasks"]["lease_lost_repeatedly"], 1);
    assert_eq!(active["tasks"]["max_lost_lease_count"], 3);

    let (status, unaffected) = request(&app, "POST", "/api/workflows", json!({
        "workflow_id": "no-lease-loss", "workflow_type": "echo", "task_queue": "unpolled",
        "input": envelope(Payload::Array(vec![])),
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{unaffected}");
    for (selection, expected) in [("true", workflow), ("false", "no-lease-loss")] {
        let uri = format!("/api/workflows?status=running&page_size=1&task_attention={selection}");
        let (status, selected) = request(&app, "GET", &uri, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{selected}");
        assert_eq!(selected["workflows"][0]["workflow_id"], expected);
        assert_eq!(selected["task_attention_filter"], selection == "true");
        assert!(selected["next_page_token"].is_null());
    }
    let (status, filtered) = request(&app, "GET", "/api/workflows?task_attention=true&query=WorkflowId%20%3D%20%22no-lease-loss%22", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{filtered}");
    assert_eq!(filtered["workflows"], json!([]));
    let (status, rejected) = request(&app, "GET", "/api/workflows?task_attention=invalid", Value::Null).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rejected}");
    assert!(rejected["errors"]["task_attention"].is_array());

    let recovered = poll(&app, "lease-worker", "workflow").await;
    assert_eq!(recovered["task_id"], task_id);
    let (status, completed) = finish_task(&app, &recovered, json!([{
        "type": "complete_workflow",
        "result": envelope(Payload::Long(1)),
    }])).await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    let (status, closed) = request(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert!(closed["task_attention"].is_null());
    let inactive = metrics(&app).await;
    assert_eq!(inactive["runs"]["task_attention"], 0);
    assert_eq!(inactive["tasks"]["lease_lost_repeatedly"], 0);
    assert_eq!(inactive["tasks"]["max_lost_lease_count"], 0);

    runtime.close().await;
    database.remove().await;
}

/// Server #1683: the workflow list reads its ready-type and lease-loss
/// decorations in one statement, and skips the timeout-cleanup read when no
/// listed run can carry one. Every decoration stays as each run's own
/// describe and the former separate reads report it.
#[tokio::test]
async fn list_decorations_match_each_runs_own_reads() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "decor-worker", json!(["echo"]), json!(["Greet"])).await;
    let start_typed = async |id: &str, kind: &str| {
        let (status, body) = request(&app, "POST", "/api/workflows", json!({
            "workflow_id": id, "workflow_type": kind, "task_queue": "test",
            "input": envelope(Payload::Array(vec![])),
        })).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["run_id"].as_str().unwrap().to_owned()
    };
    // A closed run carries no decoration.
    start_typed("decor-completed", "echo").await;
    let task = poll(&app, "decor-worker", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Two ready activities on unregistered queues: the first by queue name is
    // the run's representative task.
    start_typed("decor-activities", "echo").await;
    let task = poll(&app, "decor-worker", "workflow").await;
    let schedule = |queue: &str| json!({"type": "schedule_activity", "activity_type": "Receipt", "queue": queue,
        "arguments": envelope(Payload::Array(vec![]))});
    let (status, body) = finish_task(&app, &task, json!([schedule("zeta-unregistered"), schedule("alpha-unregistered")])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    start_typed("decor-served", "echo").await;
    start_typed("decor-unserved", "unserved").await;
    let lease_lost = start_typed("decor-lease-lost", "echo").await;
    let both = start_typed("decor-both", "unserved").await;
    let below = start_typed("decor-below-threshold", "echo").await;
    for (run, losses) in [(&lease_lost, 4), (&both, 3), (&below, 2)] {
        database.execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_tasks SET lost_lease_count={losses},last_lease_lost_at='2026-01-02 03:04:05' WHERE workflow_run_id='{run}' AND task_type='workflow'"
        ))).await;
    }
    // An open run with a cancellation request is a timeout-cleanup candidate
    // that recorded none.
    let cancelled = start_typed("decor-cancel-requested", "echo").await;
    let (status, body) = request(&app, "POST", "/api/workflows/decor-cancel-requested/cancel", json!({})).await;
    assert!(status.is_success(), "{status}: {body}");
    let _ = cancelled;

    let unserved = json!({"task_queue": "test", "task_kind": "workflow", "type": "unserved"});
    let expected: [(&str, Option<Value>, Option<i64>); 8] = [
        ("decor-completed", None, None),
        ("decor-activities", Some(json!({"task_queue": "alpha-unregistered", "task_kind": "activity", "type": "Receipt",
            "reason": "no_registered_worker"})), None),
        ("decor-served", None, None),
        ("decor-unserved", Some(unserved.clone()), None),
        ("decor-lease-lost", None, Some(4)),
        ("decor-both", Some(unserved), Some(3)),
        ("decor-below-threshold", None, None),
        ("decor-cancel-requested", None, None),
    ];
    for query in ["page_size=50", "status=running&page_size=50", "page_size=3", "status=running&page_size=2&next_page_token=Mg=="] {
        let (status, page) = request(&app, "GET", &format!("/api/workflows?{query}"), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{query}: {page}");
        let listed = page["workflows"].as_array().unwrap();
        assert!(!listed.is_empty(), "{query}");
        for run in listed {
            let id = run["workflow_id"].as_str().unwrap();
            let (_, unsupported, losses) = expected.iter().find(|(name, ..)| *name == id)
                .unwrap_or_else(|| panic!("unexpected run {id}"));
            assert_eq!(run.get("unsupported_ready_task"), unsupported.as_ref(), "{query}: {id}");
            assert_eq!(run["task_attention"]["consecutive"].as_i64(), *losses, "{query}: {id}");
            assert!(run.get("timeout_cleanup").is_none(), "{query}: {id}");
            // The run's describe still reads attention on its own.
            let path = format!("/api/workflows/{id}/runs/{}", run["run_id"].as_str().unwrap());
            let (status, described) = request(&app, "GET", &path, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{described}");
            assert_eq!(run["task_attention"], described["task_attention"], "{query}: {id}");
            if losses.is_some() {
                assert_eq!(run["task_attention"]["reason"], "workflow_task_lease_lost");
                assert_eq!(run["task_attention"]["threshold"], 3);
                assert!(run["task_attention"]["workflow_task_id"].is_string());
                assert!(chrono::DateTime::parse_from_rfc3339(run["task_attention"]["last_lease_lost_at"].as_str().unwrap()).is_ok());
            }
        }
    }
    runtime.close().await;
    database.remove().await;
}
