use super::*;

// Server #1808 part 1: shielded cleanup inside a delivered scope, admitted
// on the original scope delivery's proof
// (`PortableLocalActivityCleanup::scopedSnapshot`).

const PROTOCOL: &str = "1.20";

async fn register_worker(app: &Router, capabilities: Value) {
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": "scope-worker", "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
        "capabilities": capabilities}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn claim(app: &Router) -> Value {
    let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": "scope-worker", "task_queue": "test", "timeout_seconds": 0}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

async fn task_call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, PROTOCOL).await
}

fn events_of<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

/// A run whose cancellation reached and delivered a scope holding a timer.
struct Delivered {
    app: Router,
    run: Value,
    resume: Value,
    scope: Value,
    scope_request: Value,
    root: Value,
    delivered: Value,
    proof: Value,
}

async fn delivered_scope(database: &TestDatabase, capabilities: Value) -> Delivered {
    let app = router(database.open().await.unwrap());
    register_worker(&app, capabilities).await;
    let run = start(&app, "scope-cleanup").await;
    let first = claim(&app).await;
    let (status, opened) = task_call(&app, &first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let scope = opened["scope_id"].clone();
    let (status, body) = task_call(&app, &first, "complete",
        json!({"commands": [{"type": "start_timer", "delay_seconds": 3600, "cancellation_scope_id": scope}]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, accepted) = request(&app, "POST", "/api/workflows/scope-cleanup/request-cancellation", json!({"cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let root = accepted["cancellation_request"].clone();
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let inherited = events_of(&history, "CancellationScopeRequested");
    assert_eq!(inherited.len(), 1, "{history}");
    let scope_request = inherited[0]["payload"]["request_id"].clone();

    let resume = claim(&app).await;
    let at = json!({"scope_id": scope, "request_id": scope_request, "sequence": 2, "call_kind": "timer"});
    let (status, prepared) = task_call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, prepared["prepared"].clone()), (StatusCode::OK, json!(true)), "{prepared}");
    let (status, delivered) = task_call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{delivered}");
    let proof = json!({"scope_id": scope, "request_id": scope_request, "delivery_history_event_id": delivered["history_event_id"]});
    Delivered { app, run, resume, scope, scope_request, root, delivered, proof }
}

/// After the scope's delivery, a shielded cleanup timer in that scope is
/// admitted on the delivery's proof and records its snapshot; a forged
/// proof is refused.
#[tokio::test]
async fn a_delivered_scope_admits_its_cleanup_timer_on_the_original_proof() {
    let database = TestDatabase::new().await;
    let Delivered { app, run, resume, scope, scope_request, root, delivered, proof } =
        delivered_scope(&database, json!(["cooperative_cancellation"])).await;

    // A forged delivery id is refused before anything is written.
    let mut forged = proof.clone();
    forged["delivery_history_event_id"] = json!("01FORGEDFORGEDFORGEDFORGED");
    let (status, refused) = task_call(&app, &resume, "complete", json!({"commands": [
        {"type": "start_timer", "delay_seconds": 1, "cancellation_scope_id": scope, "cancellation_cleanup": forged}]})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");

    let (status, body) = task_call(&app, &resume, "complete", json!({"commands": [
        {"type": "start_timer", "delay_seconds": 1, "cancellation_scope_id": scope, "cancellation_cleanup": proof}]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let cleanup = events_of(&history, "TimerScheduled").into_iter().find(|event| event["payload"]["sequence"] == 3)
        .unwrap_or_else(|| panic!("{history}"));
    let snapshot = &cleanup["payload"]["cancellation_cleanup"];
    let preparation = &events_of(&history, "CancellationScopeDelivered")[0]["payload"];
    assert_eq!((snapshot["scope_id"].clone(), snapshot["operation_scope_id"].clone(), snapshot["request_id"].clone(),
        snapshot["root_request_id"].clone(), snapshot["delivery_history_event_id"].clone(), snapshot["preparation_history_event_id"].clone()),
        (scope.clone(), scope.clone(), scope_request.clone(), root["request_id"].clone(), delivered["history_event_id"].clone(),
            preparation["preparation_history_event_id"].clone()), "{snapshot}");
    assert_eq!((snapshot["cleanup_deadline_at"].clone(), snapshot["authority_deadline_at"].clone()),
        (root["cleanup_deadline_at"].clone(), root["cleanup_deadline_at"].clone()), "{snapshot}");
}

/// A prepared local activity in the delivered scope runs as its cleanup
/// under the pending run cancellation, bounded by the original deadline.
#[tokio::test]
async fn a_delivered_scope_admits_prepared_local_cleanup_under_the_run_request() {
    let database = TestDatabase::new().await;
    let Delivered { app, run, resume, scope, scope_request, root, delivered, proof } =
        delivered_scope(&database, json!(["cooperative_cancellation", "prepared_local_activities"])).await;
    let prepare = |descriptor: Value| {
        let (app, resume) = (app.clone(), resume.clone());
        async move {
            request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/local-activities/prepare", resume["task_id"].as_str().unwrap()),
                json!({"lease_owner": resume["lease_owner"], "workflow_task_attempt": resume["workflow_task_attempt"], "sequence": 3,
                    "worker_attempt_id": "cleanup", "descriptor": descriptor}), PROTOCOL).await
        }
    };
    let descriptor = |cleanup: Value| json!({"type": "record_local_activity", "activity_type": "greet",
        "arguments": envelope(Payload::Long(3)), "cancellation_scope_id": scope, "cancellation_cleanup": cleanup});

    // A new member of the delivered scope that is not cleanup is refused.
    let (status, member) = prepare(json!({"type": "record_local_activity", "activity_type": "greet",
        "arguments": envelope(Payload::Long(3)), "cancellation_scope_id": scope})).await;
    assert_eq!((status, member["reason"].clone()), (StatusCode::CONFLICT, json!("operation_scope_cancellation_prepared")), "{member}");
    let mut forged = proof.clone();
    forged["request_id"] = json!("another-request");
    let (status, refused) = prepare(descriptor(forged)).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_cleanup_authority_mismatch")), "{refused}");

    let (status, prepared) = prepare(descriptor(proof)).await;
    assert_eq!((status, prepared["prepared"].clone()), (StatusCode::OK, json!(true)), "{prepared}");
    let snapshot = &prepared["cancellation_cleanup"];
    assert_eq!((snapshot["scope_id"].clone(), snapshot["request_id"].clone(), snapshot["root_request_id"].clone(),
        snapshot["delivery_history_event_id"].clone()),
        (scope.clone(), scope_request.clone(), root["request_id"].clone(), delivered["history_event_id"].clone()), "{prepared}");
    assert_eq!(prepared["heartbeat_deadline_at"], prepared["schedule_to_close_deadline_at"], "{prepared}");
    let attempt = prepared["activity_attempt_id"].as_str().unwrap().to_owned();

    // The pending run cancellation does not fence its own scoped cleanup.
    let operation = |route: &'static str, extra: Value| {
        let (app, resume, attempt) = (app.clone(), resume.clone(), attempt.clone());
        async move {
            let mut body = json!({"lease_owner": resume["lease_owner"], "workflow_task_attempt": resume["workflow_task_attempt"]});
            for (key, value) in extra.as_object().unwrap() {
                body[key] = value.clone();
            }
            request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/local-activities/{attempt}/{route}",
                resume["task_id"].as_str().unwrap()), body, PROTOCOL).await
        }
    };
    let (status, control) = operation("control", json!({})).await;
    assert_eq!((status, control["active"].clone()), (StatusCode::OK, json!(true)), "{control}");
    let (status, done) = operation("outcome", json!({"report": {"outcome": "completed", "result": envelope(Payload::Long(4))}})).await;
    assert_eq!((status, done["event_type"].clone()), (StatusCode::OK, json!("ActivityCompleted")), "{done}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let started = events_of(&history, "ActivityStarted");
    assert_eq!(started[0]["payload"]["local_preparation"]["cancellation_cleanup"]["scope_id"], scope, "{history}");
    // Replay reads the cleanup's authored scope and its preparation on the
    // scheduled event.
    let scheduled = events_of(&history, "ActivityScheduled");
    assert_eq!((scheduled[0]["payload"]["activity"]["cancellation_scope_id"].clone(),
        scheduled[0]["payload"]["local_preparation"]["cancellation_cleanup"]["scope_id"].clone()), (scope.clone(), scope.clone()), "{history}");
}

/// Scoped cleanup whose claim was lost is recovered by the next claim and
/// retried under the same proof.
#[tokio::test]
async fn recovered_scoped_cleanup_retries_under_its_original_proof() {
    recovered_scoped_cleanup(false).await;
}

/// The same after a shielded cleanup timer fired first.
#[tokio::test]
async fn recovered_scoped_cleanup_after_a_cleanup_timer_retries_under_its_original_proof() {
    recovered_scoped_cleanup(true).await;
}

async fn recovered_scoped_cleanup(timer_first: bool) {
    let database = TestDatabase::new().await;
    let Delivered { app, run, mut resume, scope, proof, .. } =
        delivered_scope(&database, json!(["cooperative_cancellation", "prepared_local_activities"])).await;
    let mut sequence = 3;
    if timer_first {
        let (status, body) = task_call(&app, &resume, "complete", json!({"commands": [
            {"type": "start_timer", "delay_seconds": 1, "cancellation_scope_id": scope, "cancellation_cleanup": proof}]})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        resume = claim(&app).await;
        assert!(resume.is_object(), "the fired cleanup timer resumes the run");
        sequence = 4;
    }
    let descriptor = json!({"type": "record_local_activity", "activity_type": "greet", "arguments": envelope(Payload::Long(3)),
        "cancellation_scope_id": scope, "cancellation_cleanup": proof, "retry_policy": {"max_attempts": 3}});
    let call = |task: &Value, route: &str, body: Value| {
        let (app, url) = (app.clone(), format!("/api/worker/workflow-tasks/{}/local-activities/{route}", task["task_id"].as_str().unwrap()));
        let mut body = body;
        body["lease_owner"] = task["lease_owner"].clone();
        body["workflow_task_attempt"] = task["workflow_task_attempt"].clone();
        async move { request_protocol(&app, "POST", &url, body, PROTOCOL).await }
    };
    let (status, first) = call(&resume, "prepare", json!({"sequence": sequence, "worker_attempt_id": "cleanup-1", "descriptor": descriptor})).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let attempt = first["activity_attempt_id"].as_str().unwrap().to_owned();
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
        resume["task_id"].as_str().unwrap()))).await;
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE activity_attempts SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id='{attempt}'"))).await;

    let next = claim(&app).await;
    let (status, recovered) = call(&next, "recover", json!({"sequence": sequence, "descriptor": descriptor})).await;
    assert_eq!((status, recovered["event_type"].clone()), (StatusCode::OK, json!("ActivityRetryScheduled")), "{recovered}");
    // After a fired cleanup timer the run also holds that timer's older
    // wake-up, which takes the claim; it takes over the scheduled retry.
    let retried = claim(&app).await;
    assert_eq!(json!([retried["task_id"].clone()]) == recovered["created_task_ids"], !timer_first, "{recovered} {retried}");
    let (status, second) = call(&retried, "prepare", json!({"sequence": sequence, "worker_attempt_id": "cleanup-2", "descriptor": descriptor})).await;
    assert_eq!((status, second["prepared"].clone(), second["attempt_number"].clone()), (StatusCode::OK, json!(true), json!(2)), "{second}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events_of(&history, "ActivityStarted").len(), 2, "{history}");
    // Only the claim that prepared remains open; the retry's own task was
    // consumed.
    let sql = format!("SELECT id, status FROM workflow_tasks WHERE workflow_run_id='{}' AND task_type='workflow' AND status IN ('ready','leased')",
        run["run_id"].as_str().unwrap());
    let open = text_rows(&database, &sql, &sql, &sql).await;
    assert_eq!(open.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(), vec![retried["task_id"].as_str().unwrap().to_owned()], "{open:?}");
}
