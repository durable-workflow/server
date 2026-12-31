use super::*;

fn quick_queries(runtime: Runtime) -> Runtime {
    runtime.with_query_task_config(durable_workflow_server::runtime::QueryTaskConfig {
        timeout_seconds: 1,
        ..Default::default()
    })
}

async fn query(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    request(app, "POST", path, body).await
}

fn assert_refusal(response: &(StatusCode, Value), status: StatusCode, reason: &str, message: &str) {
    assert_eq!(response.0, status, "{}", response.1);
    assert_eq!(response.1["reason"], reason, "{}", response.1);
    assert_eq!(response.1["message"], message, "{}", response.1);
    assert_eq!(response.1["control_plane"]["operation"], "query");
    assert_eq!(response.1["control_plane"]["operation_name_field"], "query_name");
    assert_eq!(response.1["control_plane"]["reason"], reason);
}

// Published PHP refuses a query no worker can take with the first failing
// route check, after waiting up to the query timeout for a worker to
// register when none is available.
#[tokio::test]
async fn unroutable_queries_wait_then_refuse_like_php() {
    let database = TestDatabase::new().await;
    let app = router(quick_queries(database.open().await.unwrap()));
    start(&app, "unrouted").await;
    let started = std::time::Instant::now();
    let refused = query(&app, "/api/workflows/unrouted/query/state", json!({})).await;
    assert!(started.elapsed() >= std::time::Duration::from_millis(900), "{:?}", started.elapsed());
    assert_refusal(&refused, StatusCode::CONFLICT, "query_worker_unavailable",
        "No active worker is registered on task queue [test].");
    assert_eq!(refused.1["target_scope"], "instance");
    assert_eq!(refused.1["query_name"], "state");
    assert!(refused.1["result"].is_null() && refused.1.get("result").is_some());
    register(&app, "plain", json!(["echo"]), json!([])).await;
    assert_refusal(&query(&app, "/api/workflows/unrouted/query/state", json!({})).await, StatusCode::CONFLICT,
        "query_worker_unavailable",
        "Active workers are registered on task queue [test], but none are accepting workflow query tasks.");
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id":"other","task_queue":"test",
        "runtime":"php","supported_workflow_types":["other"],"supported_activity_types":[],"capabilities":["query_tasks"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // An incompatible worker refuses at once: only an unavailable route waits.
    let started = std::time::Instant::now();
    assert_refusal(&query(&app, "/api/workflows/unrouted/query/state", json!({})).await, StatusCode::CONFLICT,
        "query_worker_incompatible",
        "Query-capable workers on task queue [test] do not advertise workflow type [echo].");
    assert!(started.elapsed() < std::time::Duration::from_millis(900), "{:?}", started.elapsed());
}

// Admission checks run in PHP's order with PHP's bodies, and a run that
// declares no queries leaves the query name to the worker.
#[tokio::test]
async fn query_admission_follows_php() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let missing = query(&app, "/api/workflows/missing/query/state", json!({})).await;
    assert_refusal(&missing, StatusCode::NOT_FOUND, "instance_not_found", "Workflow not found.");
    // Started before any worker registers, so the run records no contract.
    let started = start(&app, "contractless").await;
    query_worker(&app, "answering").await;
    let task = poll(&app, "answering", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let historical = query(&app, "/api/workflows/contractless/runs/not-current/query/state", json!({})).await;
    assert_eq!(historical.0, StatusCode::CONFLICT, "{}", historical.1);
    assert_eq!(historical.1["reason"], "historical_run_command_rejected");
    assert_eq!(historical.1["control_plane"]["operation"], "query");
    let invalid = request_refused(&app, "POST", "/api/workflows/contractless/query/state", json!({"input":"x"}), "input not a list").await;
    assert_refusal(&invalid, StatusCode::UNPROCESSABLE_ENTITY, "validation_failed", "The input field must be a list or an object.");
    assert_eq!(invalid.1["validation_errors"], json!({"input":["The input field must be a list or an object."]}));
    let waiting = {
        let app = app.clone();
        tokio::spawn(async move { query(&app, "/api/workflows/contractless/query/undeclared", json!({})).await })
    };
    let claim = await_query(&app, "answering").await;
    assert_eq!(claim["run_id"], started["run_id"]);
    assert_eq!(claim["query_name"], "undeclared");
    let result = envelope(Payload::Long(7));
    let receipt = request(&app, "POST",
        &format!("/api/worker/query-tasks/{}/complete", claim["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":claim["lease_owner"],"query_task_attempt":claim["query_task_attempt"],"result_envelope":result})).await;
    assert_eq!(receipt.0, StatusCode::OK, "{}", receipt.1);
    let answer = waiting.await.unwrap();
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(answer.1["target_scope"], "instance");
    assert_eq!(answer.1["result_envelope"], result);
    assert_eq!(answer.1["control_plane"]["operation"], "query");
    assert_eq!(answer.1["control_plane"]["result_envelope"], result);
    // Closed runs of every status answer queries: query_closed_runs.rs.
}

// Server #2345: more open queries make each one slower, so the 17th waits for
// a place instead of a refusal.
#[tokio::test]
async fn a_query_beyond_sixteen_waits_for_the_first_one_to_end() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    query_worker(&app, "query-worker").await;
    start(&app, "crowded").await;
    let task = poll(&app, "query-worker", "workflow").await;
    let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
    let done = request(&app, "POST", &path, completion(&task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}]))).await;
    assert_eq!(done.0, StatusCode::OK, "{}", done.1);
    let path = "/api/workflows/crowded/query/state";
    let input = json!({"input": envelope(Payload::Array(vec![Payload::Long(1)]))});
    let mut callers = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let (app, input) = (app.clone(), input.clone());
        callers.spawn(async move { query(&app, path, input).await });
    }
    let first = await_query(&app, "query-worker").await;
    let mut claims = vec![];
    for _ in 1..16 {
        claims.push(await_query(&app, "query-worker").await);
    }

    // No place ends in this caller's time.
    let refused = query(&router(quick_queries(runtime.clone())), path, input.clone()).await;
    assert_refusal(&refused, StatusCode::TOO_MANY_REQUESTS, "query_task_queue_full",
        "Query task queue [test] in namespace [default] reached the configured pending limit of 16.");

    let late = tokio::spawn({
        let (app, input) = (app.clone(), input.clone());
        async move { query(&app, path, input).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let stored = request(&app, "GET", "/api/task-queues/test", Value::Null).await.1;
    assert_eq!(stored["admission"]["query_tasks"]["approximate_pending_count"], 0, "{stored}");
    let answer = async |claim: &Value| {
        let path = format!("/api/worker/query-tasks/{}/complete", claim["query_task_id"].as_str().unwrap());
        let sent = request(&app, "POST", &path, json!({"lease_owner":"query-worker",
            "query_task_attempt":claim["query_task_attempt"],"result":7,"result_envelope":envelope(Payload::Long(7))})).await;
        assert_eq!(sent.0, StatusCode::OK, "{}", sent.1);
    };
    answer(&first).await;
    claims.push(await_query(&app, "query-worker").await);
    for claim in &claims {
        answer(claim).await;
    }
    let late = late.await.unwrap();
    assert_eq!(late.0, StatusCode::OK, "{}", late.1);
    while let Some(answered) = callers.join_next().await {
        let answered = answered.unwrap();
        assert_eq!(answered.0, StatusCode::OK, "{}", answered.1);
    }
    runtime.close().await;
    database.remove().await;
}

// A worker that replays a long run can't send a heartbeat meanwhile. Its
// answer counts as one, as for a workflow task (Server #2264).
#[tokio::test]
async fn the_answer_of_a_silent_worker_counts() {
    if !server_windows("query_responses::the_answer_of_a_silent_worker_counts") {
        return;
    }
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    query_worker(&app, "busy").await;
    start(&app, "long").await;
    let task = poll(&app, "busy", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let silent = |status: &str| {
        let heard = (chrono::Utc::now() - chrono::Duration::seconds(45)).format("%Y-%m-%d %H:%M:%S");
        sqlx::AssertSqlSafe(format!("UPDATE workflow_worker_registrations SET status='{status}', last_heartbeat_at='{heard}' WHERE worker_id='busy'"))
    };
    for report in ["complete", "fail"] {
        let caller = tokio::spawn({
            let app = app.clone();
            let input = json!({"input": envelope(Payload::Array(vec![Payload::Long(1)]))});
            async move { query(&app, "/api/workflows/long/query/state", input).await }
        });
        let claim = await_query(&app, "busy").await;
        let path = format!("/api/worker/query-tasks/{}/{report}", claim["query_task_id"].as_str().unwrap());
        let mut body = json!({"lease_owner":"busy","query_task_attempt":claim["query_task_attempt"]});
        if report == "complete" {
            body["result_envelope"] = envelope(Payload::Long(7));
            body["result"] = json!(7);
        } else {
            body["failure"] = json!({"reason":"query_rejected","message":"no"});
        }

        // A registration that was replaced is over, silent or not.
        database.execute(silent("superseded")).await;
        let refused = query(&app, &path, body.clone()).await;
        assert_eq!((refused.0, &refused.1["reason"]), (StatusCode::CONFLICT, &json!("stale_worker_registration")), "{}", refused.1);

        database.execute(silent("active")).await;
        let sent = query(&app, &path, body).await;
        assert_eq!(sent.0, StatusCode::OK, "{report}: {}", sent.1);
        let answer = caller.await.unwrap();
        assert_eq!(answer.0, if report == "complete" { StatusCode::OK } else { StatusCode::CONFLICT }, "{}", answer.1);
    }
}
