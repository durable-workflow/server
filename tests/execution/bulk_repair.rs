//! Server #2043: bulk repair of replay-blocked runs (with filters, dry run,
//! bounded batch size, and per-run refusal reporting) plus explicit `wake` for
//! waiting runs.
use super::task_retry::{block, completes_run, repair_worker, unsafe_poll};
use super::*;

async fn setup() -> (TestDatabase, Runtime, Router) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    repair_worker(&app).await;
    (database, runtime, app)
}

async fn start_typed(app: &Router, workflow_id: &str, workflow_type: &str, queue: &str) -> String {
    let (status, body) = request(
        app,
        "POST",
        "/api/workflows",
        json!({
            "workflow_id": workflow_id,
            "workflow_type": workflow_type,
            "task_queue": queue,
            "input": [],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["run_id"].as_str().unwrap().to_owned()
}

async fn register_queue_worker(app: &Router, worker_id: &str, queue: &str, types: &[&str]) {
    let (status, body) = request(
        app,
        "POST",
        "/api/worker/register",
        json!({
            "worker_id": worker_id,
            "task_queue": queue,
            "runtime": "php",
            "capabilities": [],
            "supported_workflow_types": types,
            "supported_activity_types": [],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn poll_queue(app: &Router, worker_id: &str, queue: &str) -> Value {
    let (status, body) = request(
        app,
        "POST",
        "/api/worker/workflow-tasks/poll",
        json!({"worker_id": worker_id, "task_queue": queue, "timeout_seconds": 0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

#[tokio::test]
async fn bulk_repair_filters_previews_bounds_and_repairs_blocked_runs() {
    let (database, runtime, app) = setup().await;
    register_queue_worker(&app, "worker-other", "other-q", &["echo", "other"]).await;
    register_queue_worker(&app, "worker-main-types", "test", &["echo", "other"]).await;

    let run_a = start_typed(&app, "blk-a", "echo", "test").await;
    let run_b = start_typed(&app, "blk-b", "echo", "test").await;
    let run_c = start_typed(&app, "blk-c", "other", "test").await;
    let run_d = start_typed(&app, "blk-d", "echo", "other-q").await;

    for _ in 0..3 {
        let task = poll_queue(&app, "worker-main-types", "test").await;
        assert!(task.is_object(), "{task}");
        block(&app, &task).await;
    }
    let task_d = poll_queue(&app, "worker-other", "other-q").await;
    assert!(task_d.is_object(), "{task_d}");
    block(&app, &task_d).await;

    // Pin distinct blocked_since timestamps and far-future pauses so only repair makes them pollable.
    database
        .execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_tasks SET available_at='2099-01-01 00:00:00', blocked_since='2026-01-01 00:00:00' WHERE workflow_run_id='{run_a}'"
        )))
        .await;
    database
        .execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_tasks SET available_at='2099-01-01 00:00:00', blocked_since='2026-06-01 00:00:00' WHERE workflow_run_id='{run_b}'"
        )))
        .await;
    database
        .execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_tasks SET available_at='2099-01-01 00:00:00', blocked_since='2026-06-01 00:00:00' WHERE workflow_run_id='{run_c}'"
        )))
        .await;
    database
        .execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_tasks SET available_at='2099-01-01 00:00:00', blocked_since='2026-06-01 00:00:00' WHERE workflow_run_id='{run_d}'"
        )))
        .await;

    // Validation checks.
    for invalid in [
        json!({"limit": 0}),
        json!({"limit": 501}),
        json!({"unknown_field": true}),
        json!({"wake": true, "blocked_after": "2026-01-01T00:00:00Z"}),
        json!({"blocked_after": "2026-06-02T00:00:00Z", "blocked_before": "2026-06-01T00:00:00Z"}),
        json!({"queue": "a", "task_queue": "b"}),
    ] {
        let (status, body) = published_schemas::refusing(
            "invalid bulk repair options",
            request(&app, "POST", "/api/workflows/repair", invalid),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    // Dry run with filters: workflow_type + task_queue + blocked_after.
    let (status, dry) = request(
        &app,
        "POST",
        "/api/workflows/repair",
        json!({
            "workflow_type": "echo",
            "task_queue": "test",
            "blocked_after": "2026-03-01T00:00:00Z",
            "dry_run": true,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{dry}");
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["matched"], 1, "{dry}");
    assert_eq!(dry["processed"], 0, "{dry}");
    assert_eq!(dry["remaining"], 0, "{dry}");
    assert_eq!(dry["runs"].as_array().unwrap().len(), 1, "{dry}");
    assert_eq!(dry["runs"][0]["workflow_id"], "blk-b");
    assert_eq!(dry["runs"][0]["outcome"], "matched");

    // Dry run did not modify blk-b's pause.
    let still_waiting = poll_queue(&app, "worker-main-types", "test").await;
    assert!(still_waiting.is_null(), "dry run must not advance tasks: {still_waiting}");

    // Bounded bulk repair on workflow_type=echo, queue=test with limit=1 repairs blk-a first (oldest blocked_since).
    let (status, batch1) = request(
        &app,
        "POST",
        "/api/workflows/repair",
        json!({
            "workflow_type": "echo",
            "queue": "test",
            "limit": 1,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{batch1}");
    assert_eq!(batch1["matched"], 2, "{batch1}");
    assert_eq!(batch1["processed"], 1, "{batch1}");
    assert_eq!(batch1["repaired"], 1, "{batch1}");
    assert_eq!(batch1["refused"], 0, "{batch1}");
    assert_eq!(batch1["remaining"], 1, "{batch1}");
    assert_eq!(batch1["runs"][0]["workflow_id"], "blk-a");
    assert_eq!(batch1["runs"][0]["outcome"], "repair_dispatched");
    assert!(batch1["runs"][0]["command_id"].is_string());

    // Only blk-a is immediately pollable; complete it so the next batch picks up blk-b.
    let polled_a = poll_queue(&app, "worker-main-types", "test").await;
    assert_eq!(polled_a["workflow_id"], "blk-a", "{polled_a}");
    let (done_status, done_body) = finish_task(&app, &polled_a, completes_run()).await;
    assert_eq!(done_status, StatusCode::OK, "{done_body}");

    let (status, batch2) = request(
        &app,
        "POST",
        "/api/workflows/repair",
        json!({
            "workflow_type": "echo",
            "queue": "test",
            "limit": 10,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{batch2}");
    assert_eq!(batch2["matched"], 1, "{batch2}");
    assert_eq!(batch2["repaired"], 1, "{batch2}");
    assert_eq!(batch2["remaining"], 0, "{batch2}");
    assert_eq!(batch2["runs"][0]["workflow_id"], "blk-b");

    // blk-c (other type) and blk-d (other queue) remain untouched.
    let polled_b = poll_queue(&app, "worker-main-types", "test").await;
    assert_eq!(polled_b["workflow_id"], "blk-b", "{polled_b}");
    let none_left = poll_queue(&app, "worker-main-types", "test").await;
    assert!(none_left.is_null(), "blk-c should not have been repaired: {none_left}");
    let none_other_q = poll_queue(&app, "worker-other", "other-q").await;
    assert!(none_other_q.is_null(), "blk-d should not have been repaired: {none_other_q}");

    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn bulk_repair_reports_per_run_refusals_without_aborting_batch() {
    let (database, runtime, app) = setup().await;

    let run_expired = start_typed(&app, "blk-expired", "echo", "test").await;
    let first = unsafe_poll(&app, "workflow").await;
    assert_eq!(first["workflow_id"], "blk-expired");
    let (wait_status, wait_body) = finish_task(
        &app,
        &first,
        json!([{"type": "start_timer", "delay_seconds": 300}]),
    )
    .await;
    assert_eq!(wait_status, StatusCode::OK, "{wait_body}");
    let (sig_status, sig_body) = request(
        &app,
        "POST",
        "/api/workflows/blk-expired/signal/finish",
        json!({"input": [1]}),
    )
    .await;
    assert_eq!(sig_status, StatusCode::ACCEPTED, "{sig_body}");

    let run_ok = start_typed(&app, "blk-ok", "echo", "test").await;

    for _ in 0..2 {
        let task = unsafe_poll(&app, "workflow").await;
        block(&app, &task).await;
    }
    // Cancel the first run and expire its cleanup deadline so single-run repair refuses it.
    let (status, cancel) = request(
        &app,
        "POST",
        "/api/workflows/blk-expired/cancel",
        json!({"reason": "stop"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{cancel}");
    database
        .execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_runs SET cancellation_deadline_at='2020-01-01 00:00:00' WHERE id='{run_expired}'"
        )))
        .await;
    database
        .execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_tasks SET available_at='2099-01-01 00:00:00' WHERE workflow_run_id IN ('{run_expired}','{run_ok}')"
        )))
        .await;

    let (status, result) = request(&app, "POST", "/api/workflows/repair", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["matched"], 2, "{result}");
    assert_eq!(result["processed"], 2, "{result}");
    assert_eq!(result["repaired"], 1, "{result}");
    assert_eq!(result["refused"], 1, "{result}");
    assert_eq!(result["remaining"], 0, "{result}");

    let runs = result["runs"].as_array().unwrap();
    let expired_entry = runs
        .iter()
        .find(|entry| entry["workflow_id"] == "blk-expired")
        .expect("expired run reported");
    assert_eq!(expired_entry["outcome"], "refused", "{expired_entry}");
    assert_eq!(
        expired_entry["reason"], "cancellation_deadline_expired",
        "{expired_entry}"
    );

    let ok_entry = runs
        .iter()
        .find(|entry| entry["workflow_id"] == "blk-ok")
        .expect("healthy blocked run reported");
    assert_eq!(ok_entry["outcome"], "repair_dispatched", "{ok_entry}");

    // The healthy run is immediately pollable.
    let polled = unsafe_poll(&app, "workflow").await;
    assert_eq!(polled["workflow_id"], "blk-ok", "{polled}");

    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn repair_wake_option_schedules_a_task_for_waiting_runs_individually_and_in_bulk() {
    let (database, runtime, app) = setup().await;

    for id in ["wait-single", "wait-bulk"] {
        start_typed(&app, id, "echo", "test").await;
        let task = unsafe_poll(&app, "workflow").await;
        let (status, done) = finish_task(
            &app,
            &task,
            json!([{"type": "open_condition_wait", "condition_key": "ready"}]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{done}");
        assert_eq!(done["run_status"], "waiting", "{done}");
    }

    // Ordinary repair on a waiting run without wake returns repair_not_needed.
    let (status, ordinary) = request(&app, "POST", "/api/workflows/wait-single/repair", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{ordinary}");
    assert_eq!(ordinary["outcome"], "repair_not_needed", "{ordinary}");

    // Invalid wake value is refused with 422.
    let (status, invalid) = request(
        &app,
        "POST",
        "/api/workflows/wait-single/repair",
        json!({"wake": "yes"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}");

    // Explicit wake on single repair dispatches a new workflow task.
    let (status, woken) = request(
        &app,
        "POST",
        "/api/workflows/wait-single/repair",
        json!({"wake": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{woken}");
    assert_eq!(woken["outcome"], "repair_dispatched", "{woken}");

    let task = unsafe_poll(&app, "workflow").await;
    assert_eq!(task["workflow_id"], "wait-single", "{task}");
    let (status, done) = finish_task(&app, &task, completes_run()).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["run_status"], "completed", "{done}");

    // Wake on a closed run is still refused by single-run repair rules.
    let (status, closed) = request(
        &app,
        "POST",
        "/api/workflows/wait-single/repair",
        json!({"wake": true}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{closed}");
    assert_eq!(closed["reason"], "run_not_active", "{closed}");

    // Bulk repair without wake does not select the non-blocked waiting run.
    let (status, no_wake) = request(
        &app,
        "POST",
        "/api/workflows/repair",
        json!({"dry_run": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{no_wake}");
    assert_eq!(no_wake["matched"], 0, "{no_wake}");

    // Bulk repair with wake: true and dry_run: true previews wait-bulk without creating a task.
    let (status, dry_wake) = request(
        &app,
        "POST",
        "/api/workflows/repair",
        json!({"wake": true, "dry_run": true, "workflow_type": "echo", "queue": "test"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{dry_wake}");
    assert_eq!(dry_wake["matched"], 1, "{dry_wake}");
    assert_eq!(dry_wake["runs"][0]["workflow_id"], "wait-bulk");

    // Bulk repair with wake: true wakes wait-bulk so a worker can poll and finish it.
    let (status, bulk_woken) = request(
        &app,
        "POST",
        "/api/workflows/repair",
        json!({"wake": true, "workflow_type": "echo", "queue": "test"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bulk_woken}");
    assert_eq!(bulk_woken["matched"], 1, "{bulk_woken}");
    assert_eq!(bulk_woken["repaired"], 1, "{bulk_woken}");
    assert_eq!(bulk_woken["runs"][0]["workflow_id"], "wait-bulk");
    assert_eq!(bulk_woken["runs"][0]["outcome"], "repair_dispatched");

    let task = unsafe_poll(&app, "workflow").await;
    assert_eq!(task["workflow_id"], "wait-bulk", "{task}");
    let (status, done) = finish_task(&app, &task, completes_run()).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["run_status"], "completed", "{done}");

    runtime.close().await;
    database.remove().await;
}
