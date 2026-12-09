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
    trace_poll(app, json!({"worker_id":"origin-worker","task_queue":"test","poll_request_id":id,
        "timeout_seconds":timeout,"registration_token":registration["registration_token"]}), opt_in, "1.19").await
}

async fn trace_poll(app: &Router, body: Value, opt_in: bool, protocol: &str) -> (StatusCode, Value) {
    trace_poll_path(app, "/api/worker/workflow-tasks/poll", body, opt_in, protocol).await
}

async fn trace_poll_path(app: &Router, path: &str, body: Value, opt_in: bool, protocol: &str) -> (StatusCode, Value) {
    let mut poll = Request::builder().method("POST").uri(path)
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-durable-workflow-protocol-version", protocol);
    if opt_in {
        poll = poll.header("x-durable-workflow-observability-context", "1");
    }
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
    assert_eq!(profile["operations"], json!(["start", "signal", "update", "cancel"]));
    assert_eq!(profile["claim_types"], json!(["workflow", "activity"]));
    assert_eq!(profile["links_schema"], "durable-workflow.trace-links");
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

const COMMAND_WORKER: &str = "command-trace-worker";

async fn command_registration(app: &Router, queue: &str, protocol: &str) -> Value {
    let parameters = json!([{"name":"value","type":"int","required":true,"variadic":false,
        "default_available":false,"allows_null":false}]);
    let mut capabilities = vec!["workflow_updates"];
    if protocol == "1.20" {
        capabilities.push("cooperative_cancellation");
    }
    let (status, worker) = request_protocol(app, "POST", "/api/worker/register", json!({
        "worker_id":COMMAND_WORKER,"task_queue":queue,"runtime":"php","supported_workflow_types":["echo"],
        "capabilities":capabilities,"workflow_command_contracts":{"echo":{
            "signals":["finish"],"signal_contracts":[{"name":"finish","parameters":parameters}],
            "updates":["set"],"update_validators":[],"update_contracts":[{"name":"set","parameters":parameters}]
        }}
    }), protocol).await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(worker["registration_token"].is_string());
    worker
}

async fn command_poll(app: &Router, queue: &str, id: &str, worker: &Value, opt_in: bool) -> Value {
    let (status, answer) = trace_poll(app, json!({"worker_id":COMMAND_WORKER,"task_queue":queue,
        "poll_request_id":id,"timeout_seconds":0,"registration_token":worker["registration_token"]}), opt_in, "1.19").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer
}

fn command_carrier(mut body: Value, request_id: &str, parent: &str) -> Value {
    body["request_id"] = json!(request_id);
    body["observability_context"] = json!({"schema":"durable-workflow.trace-context","version":1,
        "carrier":{"traceparent":parent,"tracestate":"private=drop"}});
    body
}

fn assert_command_link(answer: &Value, receipt: &Value, parent: &str) {
    let task = &answer["task"];
    assert_eq!(task["workflow_command_id"], receipt["command_id"]);
    assert_eq!(task["observability_links"], json!({"schema":"durable-workflow.trace-links","version":1,
        "task_id":task["task_id"],"run_id":receipt["run_id"],"namespace":"default","links":[
            {"kind":"command","command_id":receipt["command_id"],"context":{
                "schema":"durable-workflow.trace-context","version":1,"carrier":{"traceparent":parent}
            }}
        ]}));
}

#[tokio::test]
async fn an_opted_in_command_link_follows_its_grant_and_stays_out_of_portable_history() {
    const SIGNAL_PARENT: &str = "00-11111111111111111111111111111111-1111111111111111-01";
    const UPDATE_PARENT: &str = "00-22222222222222222222222222222222-2222222222222222-01";
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_observability_context(true);
    let app = router(runtime.clone());
    let disabled = router(runtime.clone().with_observability_context(false));
    let worker = command_registration(&app, "test", "1.19").await;
    let (status, started) = request(&app, "POST", "/api/workflows", json!({
        "workflow_id":"traced-commands","workflow_type":"echo","task_queue":"test",
        "input":envelope(Payload::Array(vec![])),
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let opening = command_poll(&app, "test", "opening", &worker, true).await;
    assert!(opening["task"].get("observability_links").is_none());
    let complete = finish_task(&app, &opening["task"], json!([
        {"type":"open_signal_wait","signal_name":"finish"},
        {"type":"open_signal_wait","signal_name":"finish"},
    ])).await;
    assert_eq!(complete.0, StatusCode::OK, "{}", complete.1["message"]);

    let signal_path = "/api/workflows/traced-commands/signal/finish";
    let (status, signal) = request(&app, "POST", signal_path, command_carrier(number(1), "signal-one", SIGNAL_PARENT)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{signal}");
    let duplicate = request(&app, "POST", signal_path, command_carrier(number(1), "signal-one", OTHER_PARENT)).await.1;
    assert_eq!(duplicate["command_id"], signal["command_id"]);
    let (status, second) = request(&app, "POST", signal_path, command_carrier(number(2), "signal-two", OTHER_PARENT)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{second}");
    let run = started["run_id"].as_str().unwrap();
    let (status, update) = request(&app, "POST", &format!("/api/workflows/traced-commands/runs/{run}/update/set"),
        command_carrier(number(3), "update-three", UPDATE_PARENT)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    for receipt in [&signal, &second, &update] {
        let body = receipt.to_string();
        for excluded in [SIGNAL_PARENT, UPDATE_PARENT, OTHER_PARENT, "observability_context", "observability_links"] {
            assert!(!body.contains(excluded), "leaked into the command receipt");
        }
    }

    let first = command_poll(&app, "test", "first", &worker, true).await;
    assert!(first["task"]["history_events"].to_string().contains(update["command_id"].as_str().unwrap()));
    assert_command_link(&first, &signal, SIGNAL_PARENT);
    let replay = command_poll(&app, "test", "first", &worker, true).await;
    assert_command_link(&replay, &signal, SIGNAL_PARENT);
    for (router, opt_in) in [(&app, false), (&disabled, true)] {
        let ordinary = command_poll(router, "test", "first", &worker, opt_in).await;
        assert_eq!(ordinary["task"]["task_id"], first["task"]["task_id"]);
        assert!(ordinary["task"].get("observability_links").is_none());
    }

    let moved = command_registration(&app, "other", "1.19").await;
    let other = command_poll(&app, "other", "other-queue", &moved, true).await;
    assert_eq!(other["poll_status"], "empty");
    let successor = command_registration(&app, "test", "1.19").await;
    let replacement = command_poll(&app, "test", "replacement", &successor, true).await;
    assert_eq!(replacement["task"]["task_id"], first["task"]["task_id"]);
    assert_eq!(replacement["task"]["workflow_task_attempt"], 2);
    assert_command_link(&replacement, &signal, SIGNAL_PARENT);
    let retired = command_poll(&app, "test", "replacement", &worker, true).await;
    assert_eq!(retired["task"]["task_id"], replacement["task"]["task_id"]);
    assert!(retired["task"].get("observability_links").is_none());
    let complete = finish_task(&app, &replacement["task"], json!([{"type":"start_timer","delay_seconds":600}])).await;
    assert_eq!(complete.0, StatusCode::OK, "{}", complete.1["message"]);

    let ordinary = command_poll(&app, "test", "second", &successor, false).await;
    assert_eq!(ordinary["task"]["workflow_command_id"], second["command_id"]);
    let reread = command_poll(&app, "test", "second", &successor, true).await;
    assert_eq!(reread["task"]["task_id"], ordinary["task"]["task_id"]);
    assert!(reread["task"].get("observability_links").is_none());
    let complete = finish_task(&app, &ordinary["task"], json!([{"type":"start_timer","delay_seconds":600}])).await;
    assert_eq!(complete.0, StatusCode::OK, "{}", complete.1["message"]);

    let applying = command_poll(&app, "test", "applying-update", &successor, true).await;
    assert_command_link(&applying, &update, UPDATE_PARENT);
    let complete = finish_task(&app, &applying["task"],
        json!([{"type":"complete_update","update_id":update["update_id"],"result":envelope(Payload::Long(3))}])).await;
    assert_eq!(complete.0, StatusCode::OK, "{}", complete.1["message"]);

    for suffix in ["history", "history/export"] {
        let (status, document) = request(&app, "GET", &format!("/api/workflows/traced-commands/runs/{run}/{suffix}"), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{suffix}");
        let text = document.to_string();
        for excluded in [SIGNAL_PARENT, UPDATE_PARENT, OTHER_PARENT, "observability_links", "grant_incarnation_digest"] {
            assert!(!text.contains(excluded), "leaked into {suffix}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_pending_cancellation_gets_its_own_link_on_a_new_lease() {
    const WORKFLOW: &str = "traced-cancellation";
    const SIGNAL_PARENT: &str = "00-11111111111111111111111111111111-1111111111111111-01";
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_observability_context(true);
    let app = router(runtime.clone());
    let disabled = router(runtime.clone().with_observability_context(false));
    let worker = command_registration(&app, "test", "1.20").await;
    let poll_body = |id: &str, registration: &Value| json!({"worker_id":COMMAND_WORKER,"task_queue":"test",
        "poll_request_id":id,"timeout_seconds":0,"registration_token":registration["registration_token"]});
    let started = start(&app, WORKFLOW).await;
    let run = started["run_id"].as_str().unwrap();
    let (status, opening) = trace_poll(&app, poll_body("opening", &worker), true, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{opening}");
    let complete = finish_task(&app, &opening["task"], json!([
        {"type":"open_signal_wait","signal_name":"finish"},
    ])).await;
    assert_eq!(complete.0, StatusCode::OK, "{}", complete.1);
    let (status, signal) = request(&app, "POST", &format!("/api/workflows/{WORKFLOW}/signal/finish"),
        command_carrier(number(1), "signal-before-cancellation", SIGNAL_PARENT)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{signal}");
    let (status, prior) = trace_poll(&app, poll_body("prior", &worker), true, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{prior}");
    assert_command_link(&prior, &signal, SIGNAL_PARENT);

    let (status, cancellation) = request(&app, "POST", &format!("/api/workflows/{WORKFLOW}/request-cancellation"),
        traced(json!({"reason":"caller requested cleanup","cleanup_timeout_seconds":120}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{cancellation}");
    let (status, duplicate) = request(&app, "POST", &format!("/api/workflows/{WORKFLOW}/runs/{run}/request-cancellation"),
        command_carrier(json!({"cleanup_timeout_seconds":60}), "unused", OTHER_PARENT)).await;
    assert_eq!(status, StatusCode::OK, "{duplicate}");
    assert_eq!(duplicate["duplicate"], true);
    let pending = &cancellation["cancellation_request"];
    assert_eq!(&duplicate["cancellation_request"], pending);
    let (status, prior_retry) = trace_poll(&app, poll_body("prior", &worker), true, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{prior_retry}");
    assert_eq!(prior_retry["task"]["task_id"], prior["task"]["task_id"]);
    assert_command_link(&prior_retry, &signal, SIGNAL_PARENT);

    let successor = command_registration(&app, "test", "1.20").await;
    let (status, fresh) = trace_poll(&app, poll_body("replacement", &successor), true, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{fresh}");
    let task = &fresh["task"];
    assert_eq!(task["task_id"], prior["task"]["task_id"]);
    assert_eq!(task["workflow_task_attempt"], 2);
    assert_eq!(task["workflow_command_id"], signal["command_id"]);
    assert_eq!(&task["cancellation_request"], pending);
    let parent = format!("00-{TRACE_ID}-00f067aa0ba902b7-01");
    assert_eq!(task["observability_links"], json!({"schema":"durable-workflow.trace-links","version":1,
        "namespace":"default","run_id":run,"task_id":task["task_id"],"links":[
            {"kind":"command","command_id":pending["request_id"],"context":{
                "schema":"durable-workflow.trace-context","version":1,"carrier":{"traceparent":parent}
            }}
        ]}));
    let (status, retry) = trace_poll(&app, poll_body("replacement", &successor), true, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{retry}");
    assert_eq!(retry["task"]["observability_links"], task["observability_links"]);
    for (router, worker, opt_in) in [(&app, &worker, true), (&app, &successor, false), (&disabled, &successor, true)] {
        let (status, ordinary) = trace_poll(router, poll_body("replacement", worker), opt_in, "1.20").await;
        assert_eq!(status, StatusCode::OK, "{ordinary}");
        assert_eq!(ordinary["task"]["task_id"], task["task_id"]);
        assert!(ordinary["task"].get("observability_links").is_none());
    }
    for document in [cancellation, duplicate] {
        assert!(!document.to_string().contains("traceparent"));
    }
    for suffix in ["history", "history/export"] {
        let (status, document) = request(&app, "GET", &format!("/api/workflows/{WORKFLOW}/runs/{run}/{suffix}"), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{document}");
        let text = document.to_string();
        assert!(text.contains(task["cancellation_request"]["request_id"].as_str().unwrap()));
        for excluded in ["traceparent", "observability_links", "grant_incarnation_digest"] {
            assert!(!text.contains(excluded), "leaked into {suffix}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn provisional_activity_origin_and_avro_json_preserve_the_binary_receipt() {
    const ACTIVITY_POLL: &str = "/api/worker/activity-tasks/poll";
    let database = TestDatabase::new().await;
    let runtime = database
        .open()
        .await
        .unwrap()
        .with_avro_json_activity_poll(true)
        .with_observability_context(true);
    let app = router(runtime.clone());
    let (status, worker) = request_protocol(
        &app,
        "POST",
        "/api/worker/register",
        json!({"worker_id":"worker","task_queue":"test","runtime":"rust",
            "supported_workflow_types":["echo"],"supported_activity_types":["act"],
            "capabilities":["activity_delivery_release_v1","avro_json_activity_arguments_v1"]}),
        "1.20",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{worker}");
    let start = traced(
        json!({"workflow_id":"activity-origin","workflow_type":"echo",
        "task_queue":"test","input":envelope(Payload::Array(vec![]))}),
    );
    let parent = start["observability_context"]["carrier"]["traceparent"].clone();
    let (status, started) = request(&app, "POST", "/api/workflows", start).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let workflow = poll(&app, "worker", "workflow").await;
    let arguments = envelope(Payload::Array(vec![Payload::Long(i64::MAX)]));
    let command = json!({"type":"schedule_activity","activity_type":"act",
        "arguments":arguments,"schedule_to_start_timeout":600});
    assert_eq!(
        finish_task(&app, &workflow, json!([command])).await.0,
        StatusCode::OK
    );
    let body = json!({"worker_id":"worker","task_queue":"test","timeout_seconds":0,
        "poll_request_id":"activity-origin","registration_token":worker["registration_token"]});
    let (status, projected) =
        trace_poll_path(&app, ACTIVITY_POLL, body.clone(), true, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{projected}");
    let task = &projected["task"];
    let origin = &task["observability_context"];
    assert_eq!(origin["carrier"]["traceparent"], parent);
    assert!(origin["carrier"].get("baggage").is_none());
    assert_eq!(task["admission_required"], true);
    assert_eq!(task["arguments"]["codec"], "avro-json");
    let round_trip = ValueCodec::new()
        .unwrap()
        .transcode_avro_json(
            &serde_json::to_vec(&task["arguments"]["value"]).unwrap(),
            32 * 1024,
        )
        .unwrap();
    assert_eq!(Some(round_trip.as_str()), arguments["blob"].as_str());

    let binary = router(runtime.clone().with_avro_json_activity_poll(false));
    let (status, fallback) =
        trace_poll_path(&binary, ACTIVITY_POLL, body.clone(), true, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{fallback}");
    let mut expected = task.clone();
    expected["arguments"] = arguments.clone();
    assert_eq!(fallback["task"], expected);
    let (status, untraced) =
        trace_poll_path(&binary, ACTIVITY_POLL, body.clone(), false, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{untraced}");
    expected
        .as_object_mut()
        .unwrap()
        .remove("observability_context");
    assert_eq!(untraced["task"], expected);
    let rows = text_rows(
        &database,
        "SELECT request_id,response FROM dw_poll_receipts WHERE kind='activity'",
        "SELECT request_id,response::text FROM dw_poll_receipts WHERE kind='activity'",
        "SELECT request_id,CAST(response AS CHAR) FROM dw_poll_receipts WHERE kind='activity'",
    )
    .await;
    let [(id, receipt)] = rows.as_slice() else {
        panic!("expected one activity poll receipt");
    };
    assert_eq!(id, "activity-origin");
    assert_eq!(serde_json::from_str::<Value>(receipt).unwrap(), expected);

    let path = format!(
        "/api/worker/activity-tasks/{}/admit",
        task["task_id"].as_str().unwrap()
    );
    let (status, admitted) = request_protocol(
        &app,
        "POST",
        &path,
        json!({"lease_owner":task["lease_owner"],"activity_attempt_id":task["activity_attempt_id"],
            "registration_token":worker["registration_token"]}),
        "1.20",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{admitted}");
    let (status, after_admission) = trace_poll_path(&app, ACTIVITY_POLL, body, true, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{after_admission}");
    assert_eq!(after_admission["task"], expected);
    let history = format!(
        "/api/workflows/activity-origin/runs/{}/history",
        started["run_id"].as_str().unwrap()
    );
    for path in [history.clone(), format!("{history}/export")] {
        let (status, visible) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{visible}");
        let encoded = visible.to_string();
        assert!(
            !encoded.contains(TRACE_ID)
                && !encoded.contains("observability_context")
                && !encoded.contains("avro-json")
        );
    }
    drop(binary);
    drop(app);
    runtime.close().await;
    database.remove().await;
}
