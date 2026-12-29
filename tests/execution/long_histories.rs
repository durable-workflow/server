use super::*;
use cooperative_children::deliver;

// Server #2091: the length of a history stops no run. Above 10,000 events it
// takes its steps, ends, continues as new, and is cancelled with its cleanup.

const LONG: usize = 10_010;

async fn worker(app: &Router) {
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": "cleanup-worker", "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo", "child"], "supported_activity_types": ["act"],
        "capabilities": ["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn complete(app: &Router, task: &Value, commands: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"], "commands": commands}), "1.20").await
}

async fn finish(app: &Router, task: &Value, commands: Value) {
    let (status, body) = complete(app, task, commands).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// The next task, without its long history.
async fn poll(app: &Router, kind: &str) -> Value {
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id": "cleanup-worker", "task_queue": "test", "timeout_seconds": 0, "history_page_size": 1}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// The run's events after the first `from`.
async fn history(app: &Router, run: &Value, from: usize) -> Vec<Value> {
    use base64::Engine;
    let token = base64::engine::general_purpose::STANDARD.encode(from.to_string()).replace('=', "%3D");
    let (status, body) = request(app, "GET", &format!("/api/workflows/{}/runs/{}/history?page_size=1000&next_page_token={token}",
        run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!((status, &body["next_page_token"]), (StatusCode::OK, &Value::Null), "{body}");
    body["events"].as_array().unwrap().clone()
}

/// Gives the run side effects until its history has `LONG` events.
async fn fill(app: &Router, database: &TestDatabase, run: &Value) {
    let run_id = run["run_id"].as_str().unwrap();
    let recorded = history(app, run, 0).await.len();
    let sequences = (recorded + 1..=LONG).collect::<Vec<_>>();
    // Plain values: a subquery in each row takes MySQL hundreds of megabytes.
    for batch in sequences.chunks(1_000) {
        let values = batch.iter().map(|sequence| format!("('{}-{sequence}','{run_id}',{sequence},'SideEffectRecorded','{{}}','2026-01-01 00:00:00')", &run_id[16..]))
            .collect::<Vec<_>>().join(",");
        database.execute(sqlx::AssertSqlSafe(format!("INSERT INTO workflow_history_events(id,workflow_run_id,sequence,event_type,payload,recorded_at) VALUES {values}"))).await;
    }
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_runs SET last_history_sequence={LONG} WHERE id='{run_id}'"))).await;
}

async fn call(app: &Router, task: &Value, route: &str, mut body: Value) -> Value {
    body["lease_owner"] = task["lease_owner"].clone();
    body["workflow_task_attempt"] = task["workflow_task_attempt"].clone();
    let (status, answer) = request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{route}: {answer}");
    answer
}

fn activity() -> Value {
    json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))})
}

/// Completes the open activity and returns the workflow task after it.
async fn after_activity(app: &Router) -> Value {
    let task = poll(app, "activity").await;
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/activity-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id": task["activity_attempt_id"], "lease_owner": task["lease_owner"], "result": envelope(Payload::Null)}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    poll(app, "workflow").await
}

#[tokio::test]
async fn a_long_run_goes_on_and_ends_or_continues_as_new() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    for close in [json!({"type": "complete_workflow", "result": envelope(Payload::Null)}), json!({"type": "continue_as_new"})] {
        let continues = close["type"] == "continue_as_new";
        let run = start(&app, &format!("long-{continues}")).await;
        let task = poll(&app, "workflow").await;
        finish(&app, &task, json!([activity()])).await;
        fill(&app, &database, &run).await;
        let task = after_activity(&app).await;
        let scope = call(&app, &task, "cancellation-scopes/open", json!({"sequence": 2, "parent_scope_id": "root"})).await["scope_id"].clone();
        let mut inside = activity();
        inside["cancellation_scope_id"] = scope;
        finish(&app, &task, json!([inside])).await;
        let task = after_activity(&app).await;
        finish(&app, &task, json!([{"type": "record_side_effect", "result": envelope(Payload::Null)}, close])).await;
        let events = history(&app, &run, LONG).await;
        assert_eq!(events.last().unwrap()["event_type"], if continues { "WorkflowContinuedAsNew" } else { "WorkflowCompleted" });
        assert_eq!(events.iter().filter(|event| event["event_type"] == "ActivityCompleted").count(), 2, "{events:?}");
        let next = poll(&app, "workflow").await;
        assert_eq!(next.is_object(), continues, "{next}");
        if continues {
            assert_eq!(next["workflow_id"], run["workflow_id"]);
            assert_ne!(next["run_id"], run["run_id"]);
            finish(&app, &next, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
        }
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_long_run_is_cancelled_with_its_cleanup() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    for (kind, scoped) in [("timer", false), ("timer", true), ("child", false), ("child", true)] {
        worker(&app).await;
        let workflow = format!("long-{kind}-{scoped}");
        let run = start(&app, &workflow).await;
        let task = poll(&app, "workflow").await;
        let mut step = if kind == "timer" {
            json!({"type": "start_timer", "delay_seconds": 3600})
        } else {
            json!({"type": "start_child_workflow", "workflow_type": "child", "queue": "elsewhere", "arguments": envelope(Payload::Array(vec![])),
                "parent_close_policy": "abandon", "cancellation_policy": "try_cancel"})
        };
        let mut scope = Value::Null;
        if scoped {
            scope = call(&app, &task, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await["scope_id"].clone();
            step["cancellation_scope_id"] = scope.clone();
        }
        finish(&app, &task, json!([step])).await;
        fill(&app, &database, &run).await;

        let (status, body) = request(&app, "POST", &format!("/api/workflows/{workflow}/cancel"), json!({"reason": "customer"})).await;
        assert_eq!((status, &body["outcome"]), (StatusCode::ACCEPTED, &json!("cancellation_requested")), "{body}");
        let task = poll(&app, "workflow").await;
        let delivered = if scoped {
            let events = history(&app, &run, LONG).await;
            let request = &events.iter().find(|event| event["event_type"] == "CancellationScopeRequested").unwrap()["payload"]["request_id"];
            let at = json!({"scope_id": scope, "request_id": request, "sequence": 2, "call_kind": kind});
            call(&app, &task, "cancellation-scopes/prepare", at.clone()).await;
            call(&app, &task, "cancellation-scopes/deliver", at).await
        } else {
            deliver(&app, &task, &task["cancellation_request"], 1, kind).await.1
        };
        assert_eq!(delivered["delivered"], true, "{workflow}: {delivered}");
        finish(&app, &task, json!([activity()])).await;
        let task = after_activity(&app).await;
        finish(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
        let events = history(&app, &run, LONG).await;
        let last = events.last().unwrap();
        assert_eq!((&last["event_type"], &last["payload"]["cancellation_cleanup"]["outcome"]), (&json!("WorkflowCancelled"), &json!("completed")), "{workflow}: {last}");
        let stopped = if kind == "timer" { "TimerCancelled" } else { "ChildCancellationRequested" };
        for expected in [stopped, "ActivityCompleted"] {
            assert!(events.iter().any(|event| event["event_type"] == expected), "{workflow}: {expected}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

// The parent's close reaches an open child, however many have ended before it.
#[tokio::test]
async fn a_close_reaches_the_child_after_a_thousand_others() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let run = start(&app, "many-children").await;
    let task = poll(&app, "workflow").await;
    finish(&app, &task, json!([{"type": "start_child_workflow", "workflow_type": "child", "queue": "test", "arguments": envelope(Payload::Array(vec![])),
        "parent_close_policy": "terminate"}])).await;
    let child = poll(&app, "workflow").await;
    let (instance, parent) = (run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap());
    // Links and runs of a thousand children that have ended.
    let values = (0..1_001).map(|n| format!("('ended-{n}','ended-{n}',1,'child','child','default','completed')")).collect::<Vec<_>>().join(",");
    database.execute(sqlx::AssertSqlSafe(format!("INSERT INTO workflow_runs(id,workflow_instance_id,run_number,workflow_class,workflow_type,namespace,status) VALUES {values}"))).await;
    let values = (0..1_001).map(|n| format!("('ended-{n}','child_workflow',0,'{instance}','{parent}','ended-{n}','ended-{n}','terminate')")).collect::<Vec<_>>().join(",");
    database.execute(sqlx::AssertSqlSafe(format!("INSERT INTO workflow_links(id,link_type,sequence,parent_workflow_instance_id,parent_workflow_run_id,child_workflow_instance_id,child_workflow_run_id,parent_close_policy) VALUES {values}"))).await;
    let (status, body) = request(&app, "POST", "/api/workflows/many-children/terminate", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, child) = request(&app, "GET", &format!("/api/workflows/{}", child["workflow_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(child["status"], "terminated", "{child}");
    runtime.close().await;
    database.remove().await;
}
