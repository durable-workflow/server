//! A caller's optional trace context never changes a business outcome.
use super::*;

const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const OTHER_PARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

fn traced(mut body: Value) -> Value {
    body["observability_context"] = json!({"schema":"durable-workflow.trace-context","version":1,
        "carrier":{"traceparent":format!("00-{TRACE_ID}-00f067aa0ba902b7-01"),"baggage":"tenant.id=t1"}});
    body
}

fn number(value: i64) -> Value {
    json!({"input":envelope(Payload::Array(vec![Payload::Long(value)]))})
}

/// What a caller can observe of an outcome, without generated identifiers.
fn outcome(response: &(StatusCode, Value)) -> (StatusCode, Value, Value, Value) {
    let body = &response.1;
    (
        response.0,
        body["reason"].clone(),
        body["outcome"].clone(),
        body["update_status"].clone(),
    )
}

async fn both(app: &Router, method: &str, path: &str, body: Value) {
    let mut outcomes = Vec::new();
    for (workflow, carried) in [("trace-plain", false), ("trace-carried", true)] {
        let run = request(app, "GET", &format!("/api/workflows/{workflow}"), Value::Null)
            .await
            .1["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let path = path.replace("{workflow}", workflow).replace("{run}", &run);
        let body = if carried {
            traced(body.clone())
        } else {
            body.clone()
        };
        let response = request(app, method, &path, body).await;
        assert_ne!(
            response.1["reason"], "unsupported_request_field",
            "{path}: {}",
            response.1
        );
        outcomes.push(outcome(&response));
    }
    assert_eq!(outcomes[0], outcomes[1], "{method} {path}");
}

async fn visible(app: &Router, workflow: &str) -> Value {
    let described = request(app, "GET", &format!("/api/workflows/{workflow}"), Value::Null)
        .await
        .1;
    let observed = request(
        app,
        "GET",
        &format!("/api/workflows/{workflow}/observation"),
        Value::Null,
    )
    .await
    .1;
    let history = run_history(app, &json!(workflow), &described["run_id"]).await;
    json!({"described":described,"observed":observed,"history":history})
}

#[tokio::test]
async fn caller_trace_context_is_ignored_where_php_admits_it_and_nowhere_else() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    update_worker(&app, "trace-worker").await;
    for (workflow, carried) in [("trace-plain", false), ("trace-carried", true)] {
        let body = json!({"workflow_id":workflow,"workflow_type":"echo","task_queue":"test",
            "input":envelope(Payload::Array(vec![Payload::Long(9007199254740993)]))});
        let started = request(
            &app,
            "POST",
            "/api/workflows",
            if carried { traced(body) } else { body },
        )
        .await;
        assert_eq!(started.0, StatusCode::CREATED, "{}", started.1);
        open_update_wait(&app, "trace-worker").await;
    }
    // A start retried with a different carrier is still the same request.
    let mut retry = traced(json!({"workflow_id":"trace-carried","workflow_type":"echo",
        "task_queue":"test","duplicate_policy":"use-existing",
        "input":envelope(Payload::Array(vec![Payload::Long(9007199254740993)]))}));
    retry["observability_context"]["carrier"]["traceparent"] =
        json!("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01");
    let retried = request(&app, "POST", "/api/workflows", retry).await;
    assert_eq!(retried.0, StatusCode::OK, "{}", retried.1);
    assert_eq!(retried.1["outcome"], "returned_existing_active");
    // The returned start is recorded on the run, so the plain run gets the
    // same retry without a carrier.
    let plain_retry = request(&app, "POST", "/api/workflows", json!({"workflow_id":"trace-plain","workflow_type":"echo",
        "task_queue":"test","duplicate_policy":"use-existing",
        "input":envelope(Payload::Array(vec![Payload::Long(9007199254740993)]))})).await;
    assert_eq!(plain_retry.1["outcome"], "returned_existing_active");

    // Terminate does not admit the carrier, but published PHP ignores it
    // there like any field outside its rules.
    let started = request(&app, "POST", "/api/workflows", json!({"workflow_id":"trace-terminated","workflow_type":"echo",
        "task_queue":"test","input":envelope(Payload::Array(vec![Payload::Long(1)]))})).await;
    assert_eq!(started.0, StatusCode::CREATED, "{}", started.1);
    let terminated = request(
        &app,
        "POST",
        "/api/workflows/trace-terminated/terminate",
        traced(json!({"reason":"not admitted"})),
    )
    .await;
    assert_eq!(terminated.0, StatusCode::OK, "{}", terminated.1);
    assert_eq!(terminated.1["outcome"], "terminated");
    // Beside the carrier, other unknown signal fields are ignored, as PHP's
    // validated input leaves them.
    let mut unknown = number(1);
    unknown["business_key"] = json!("ignored");
    both(&app, "POST", "/api/workflows/{workflow}/signal/note", unknown).await;

    let mut update = terminal_updates::input("trace-current");
    both(&app, "POST", "/api/workflows/{workflow}/update/set", update).await;
    update = terminal_updates::input("trace-run");
    both(
        &app,
        "POST",
        "/api/workflows/{workflow}/runs/{run}/update/set",
        update,
    )
    .await;
    both(
        &app,
        "POST",
        "/api/workflows/{workflow}/signal/finish",
        number(7),
    )
    .await;
    both(
        &app,
        "POST",
        "/api/workflows/{workflow}/runs/{run}/signal/finish",
        number(8),
    )
    .await;
    for path in [
        "/api/workflows/{workflow}/request-cancellation",
        "/api/workflows/{workflow}/runs/{run}/request-cancellation",
    ] {
        both(&app, "POST", path, json!({"reason":"trace λ"})).await;
    }
    both(
        &app,
        "POST",
        "/api/workflows/{workflow}/runs/{run}/cancel",
        json!({"reason":"trace λ"}),
    )
    .await;
    both(
        &app,
        "POST",
        "/api/workflows/{workflow}/cancel",
        json!({"reason":"again"}),
    )
    .await;

    let plain = visible(&app, "trace-plain").await;
    let carried = visible(&app, "trace-carried").await;
    for document in [&plain, &carried] {
        let text = document.to_string();
        assert!(!text.contains(TRACE_ID) && !text.contains("observability_context"));
    }
    assert_eq!(carried["described"]["status"], "cancelled");
    let events = |document: &Value| {
        document["history"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["event_type"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(events(&plain), events(&carried));
    runtime.close().await;
    database.remove().await;
}

async fn origin_poll(app: &Router, id: &str, registration: &Value, opt_in: bool, timeout: i64) -> (StatusCode, Value) {
    let mut poll = Request::builder().method("POST").uri("/api/worker/workflow-tasks/poll")
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-durable-workflow-protocol-version", "1.19");
    if opt_in {
        poll = poll.header("x-durable-workflow-observability-context", "1");
    }
    let body = json!({"worker_id":"origin-worker","task_queue":"test","poll_request_id":id,
        "timeout_seconds":timeout,"registration_token":registration["registration_token"]});
    let response = app.clone().oneshot(poll.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn only_an_opted_in_live_workflow_claim_projects_the_persisted_start_parent() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_observability_context(true);
    let app = router(runtime.clone());
    let disabled = router(runtime.clone().with_observability_context(false));
    let info = request(&app, "GET", "/api/cluster/info", Value::Null).await.1;
    let profile = &info["worker_protocol"]["server_capabilities"]["observability_context"];
    assert_eq!(profile["schema"], "durable-workflow.trace-context");
    assert_eq!(profile["operations"], json!(["start"]));
    assert_eq!(profile["claim_types"], json!(["workflow"]));
    let info = request(&disabled, "GET", "/api/cluster/info", Value::Null).await.1;
    assert!(info["worker_protocol"]["server_capabilities"].get("observability_context").is_none());

    let worker = worker_deregistration::registration(&app, "origin-worker").await;
    let held = {
        let app = app.clone();
        let worker = worker.clone();
        tokio::spawn(async move { origin_poll(&app, "held", &worker, true, 2).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    assert!(!held.is_finished(), "the empty poll must stay held");
    let start = json!({"workflow_id":"origin","workflow_type":"echo","task_queue":"test",
        "duplicate_policy":"use-existing","input":envelope(Payload::Array(vec![]))});
    let mut started_with = traced(start.clone());
    started_with["observability_context"]["carrier"]["tracestate"] = json!("private=drop");
    let (status, started) = request(&app, "POST", "/api/workflows", started_with.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    assert!(!started.to_string().contains(TRACE_ID));
    let origin = json!({"schema":"durable-workflow.trace-context","version":1,
        "carrier":{"traceparent":started_with["observability_context"]["carrier"]["traceparent"]}});
    let (status, first) = held.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["task"]["run_id"], started["run_id"]);
    assert_eq!(first["task"]["observability_context"], origin);

    started_with["observability_context"]["carrier"]["traceparent"] = json!(OTHER_PARENT);
    let (status, duplicate) = request(&app, "POST", "/api/workflows", started_with).await;
    assert_eq!(status, StatusCode::OK, "{duplicate}");
    assert_eq!(duplicate["run_id"], started["run_id"]);
    let replay = origin_poll(&app, "held", &worker, true, 0).await.1;
    assert_eq!(replay["task"], first["task"]);

    let mut ordinary = first["task"].clone();
    ordinary.as_object_mut().unwrap().remove("observability_context");
    for (router, opted) in [(&app, false), (&disabled, true)] {
        let (status, response) = origin_poll(router, "held", &worker, opted, 0).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["task"], ordinary);
    }

    runtime.close().await;
    let runtime = database.open().await.unwrap().with_observability_context(true);
    let app = router(runtime.clone());
    let successor = worker_deregistration::registration(&app, "origin-worker").await;
    let (status, stale_registration) = origin_poll(&app, "replacement", &worker, true, 0).await;
    assert_eq!(status, StatusCode::OK, "{stale_registration}");
    assert_eq!(stale_registration["task"]["task_id"], first["task"]["task_id"]);
    assert!(stale_registration["task"].get("observability_context").is_none());
    let (status, replacement) = origin_poll(&app, "replacement", &successor, true, 0).await;
    assert_eq!(status, StatusCode::OK, "{replacement}");
    assert_eq!(replacement["task"]["observability_context"], origin);
    assert_eq!(replacement["task"]["workflow_task_attempt"], 2);

    let task = &replacement["task"];
    let (status, finished) = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        completion(task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}]))).await;
    assert_eq!(status, StatusCode::OK, "{finished}");
    let run = started["run_id"].as_str().unwrap();
    for path in ["/api/workflows/origin".to_owned(), format!("/api/workflows/origin/runs/{run}/history"),
                 format!("/api/workflows/origin/runs/{run}/history/export")] {
        let (status, response) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {response}");
        if path.ends_with("/history") {
            let fingerprints: Vec<_> = response["events"].as_array().unwrap().iter()
                .filter(|event| event["event_type"] == "StartAccepted")
                .map(|event| event["payload"]["command"]["request_fingerprint"].as_str().unwrap()).collect();
            assert_eq!(fingerprints.len(), 2);
            assert_eq!(fingerprints[0], fingerprints[1]);
        }
        let public = response.to_string();
        assert!(!public.contains(TRACE_ID) && !public.contains("observability_context") && !public.contains(OTHER_PARENT));
    }

    let disabled = router(runtime.clone().with_observability_context(false));
    let mut legacy_body = traced(start.clone());
    legacy_body["workflow_id"] = json!("disabled-origin");
    assert_eq!(request(&disabled, "POST", "/api/workflows", legacy_body).await.0, StatusCode::CREATED);
    let (status, untraced) = origin_poll(&app, "disabled-origin", &successor, true, 0).await;
    assert_eq!(status, StatusCode::OK, "{untraced}");
    assert_eq!(untraced["task"]["workflow_id"], "disabled-origin");
    assert!(untraced["task"].get("observability_context").is_none());
    runtime.close().await;
    database.remove().await;
}
