use super::*;

// Published Workflow retries a failed child as a new run of the same child
// instance while its retry policy has attempts left
// (`startChildRetryIfAvailable`). The parent keeps waiting on the same call
// and is resumed once a run of the child resolves it. The child-retries
// fixture records the same cases against published Server 2.11.7.

fn child(options: Value) -> Value {
    let mut command = json!({"type":"start_child_workflow","workflow_type":"child","arguments":envelope(Payload::Array(vec![]))});
    for (field, value) in options.as_object().unwrap() {
        command[field] = value.clone();
    }
    command
}

fn fail(non_retryable: bool) -> Value {
    json!([{"type":"fail_workflow","message":"attempt failed","exception_type":"Boom","exception_class":"Boom","non_retryable":non_retryable}])
}

fn child_events(events: &Value) -> Vec<Value> {
    events.as_array().unwrap().iter().filter(|event| event["event_type"].as_str().unwrap().starts_with("Child")).cloned().collect()
}

async fn parent_with_child(app: &Router, id: &str, options: Value) -> Value {
    register(app, "worker", json!(["echo", "child"]), json!([])).await;
    let parent = start(app, id).await;
    let task = poll(app, "worker", "workflow").await;
    assert_eq!(task["workflow_type"], "echo", "{task}");
    let (status, body) = finish_task(app, &task, json!([child(options)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    parent
}

async fn child_task(app: &Router) -> Value {
    let task = poll(app, "worker", "workflow").await;
    assert_eq!(task["workflow_type"], "child", "{task}");
    task
}

#[tokio::test]
async fn a_failed_child_is_retried_as_a_new_run_of_the_same_call() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let parent = parent_with_child(&app, "retried", json!({"retry_policy":{"max_attempts":3,"backoff_seconds":[0]},
        "execution_timeout_seconds":600,"run_timeout_seconds":300})).await;
    let first = child_task(&app).await;
    let (status, body) = finish_task(&app, &first, fail(false)).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("failed")), "{body}");

    let (_, described) = request(&app, "GET", "/api/workflows/retried", Value::Null).await;
    assert_eq!((described["status"].clone(), described["wait_kind"].clone()), (json!("waiting"), json!("child")), "{described}");
    let events = child_events(&run_history(&app, &json!("retried"), &parent["run_id"]).await);
    let kinds: Vec<_> = events.iter().map(|event| event["event_type"].clone()).collect();
    assert_eq!(kinds, [json!("ChildWorkflowScheduled"), json!("ChildRunStarted"), json!("ChildRunStarted")]);
    let (scheduled, retry) = (&events[0]["payload"], &events[2]["payload"]);
    assert_eq!(scheduled["retry_policy"], json!({"snapshot_version":1,"max_attempts":3,"backoff_seconds":[0],"non_retryable_error_types":[]}));
    assert_eq!(scheduled["timeout_policy"], json!({"snapshot_version":1,"execution_timeout_seconds":600,"run_timeout_seconds":300}));
    assert_eq!((retry["child_run_number"].clone(), retry["retry_attempt"].clone(), retry["retry_backoff_seconds"].clone()),
        (json!(2), json!(2), json!(0)), "{retry}");
    assert_eq!(retry["child_call_id"], scheduled["child_call_id"]);
    assert_ne!(retry["workflow_link_id"], scheduled["workflow_link_id"]);
    assert_eq!(retry["retry_of_child_workflow_run_id"], first["run_id"]);
    assert_eq!(retry["execution_deadline_at"], events[1]["payload"]["execution_deadline_at"], "the execution deadline spans attempts");
    assert!(retry.get("cancellation_policy").is_none(), "{retry}");

    let second = child_task(&app).await;
    assert_eq!(second["run_id"], retry["child_workflow_run_id"]);
    let (status, body) = finish_task(&app, &second, json!([{"type":"complete_workflow","result":envelope(Payload::Array(vec![]))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = poll(&app, "worker", "workflow").await;
    assert_eq!(resumed["workflow_type"], "echo", "{resumed}");
    let events = child_events(&run_history(&app, &json!("retried"), &parent["run_id"]).await);
    let completed = &events.last().unwrap()["payload"];
    assert_eq!(events.last().unwrap()["event_type"], "ChildRunCompleted");
    assert_eq!((completed["child_run_number"].clone(), completed["workflow_link_id"].clone()), (json!(2), retry["workflow_link_id"].clone()));
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_child_fails_its_parent_when_attempts_run_out_or_the_failure_is_not_retryable() {
    for (id, options, attempts, non_retryable) in [
        ("exhausted", json!({"retry_policy":{"max_attempts":2}}), 2, false),
        ("flagged", json!({"retry_policy":{"max_attempts":3}}), 1, true),
        ("named", json!({"retry_policy":{"max_attempts":3,"non_retryable_error_types":["Boom"]}}), 1, false),
        ("empty", json!({"retry_policy":{}}), 1, false),
        ("unknown-keys", json!({"retry_policy":{"maximum_attempts":2}}), 1, false),
    ] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let parent = parent_with_child(&app, id, options).await;
        for _ in 0..attempts {
            let task = child_task(&app).await;
            let (status, body) = finish_task(&app, &task, fail(non_retryable)).await;
            assert_eq!(status, StatusCode::OK, "{id}: {body}");
        }
        let resumed = poll(&app, "worker", "workflow").await;
        assert_eq!(resumed["workflow_type"], "echo", "{id}: {resumed}");
        let events = child_events(&run_history(&app, &json!(id), &parent["run_id"]).await);
        let last = events.last().unwrap();
        assert_eq!(last["event_type"], "ChildRunFailed", "{id}");
        assert_eq!(last["payload"]["child_run_number"], attempts, "{id}");
        assert_eq!(last["payload"].get("non_retryable"), non_retryable.then_some(&Value::Bool(true)), "{id}");
        assert_eq!(events.iter().filter(|event| event["event_type"] == "ChildRunStarted").count(), attempts as usize, "{id}");
        runtime.close().await;
        database.remove().await;
    }
}

/// The failure that ended the child decides about its retry. If that's the error
/// of an activity, the Server knows what it was, whatever the worker calls it.
#[tokio::test]
async fn an_activitys_error_stops_a_childs_retry_unless_the_child_handled_it() {
    let uncaught = |activity: &str| json!({"failed_step_sequence":1,"failed_activity_execution_id":activity});
    let named = ["Declined"];
    for (case, flag, types, sent, retried) in [
        ("handled", true, &[][..], json!({}), true),
        ("handled, a named type", false, &named[..], json!({}), true),
        ("uncaught", true, &[], uncaught("activity"), false),
        ("uncaught, but retryable for the worker", true, &[], json!({"failed_step_sequence":1,"failed_activity_execution_id":"activity","non_retryable":false}), true),
        ("uncaught and retryable", false, &[], uncaught("activity"), true),
        ("uncaught, a named type", false, &named, uncaught("activity"), false),
        ("another activity", true, &named, uncaught("another"), true),
    ] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        parent_with_child(&app, "activity", json!({"retry_policy":{"max_attempts":2,"non_retryable_error_types":types}})).await;
        let first = child_task(&app).await;
        let (status, body) = finish_task(&app, &first, json!([{"type":"schedule_activity","activity_type":"charge","arguments":envelope(Payload::Array(vec![])),"retry_policy":{"max_attempts":1}}])).await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        register(&app, "activities", json!([]), json!(["charge"])).await;
        let activity = poll(&app, "activities", "activity").await;
        let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/fail", activity["task_id"].as_str().unwrap()),
            json!({"lease_owner":"activities","activity_attempt_id":activity["activity_attempt_id"],
                "failure":{"message":"declined","type":"Declined","non_retryable":flag}})).await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        let task = child_task(&app).await;
        let failed = task["history_events"].as_array().unwrap().iter().find(|event| event["event_type"] == "ActivityFailed").unwrap();
        let mut command = json!({"type":"fail_workflow","message":"it failed","exception_type":"ActivityError"});
        for (field, value) in sent.as_object().unwrap() {
            command[field] = if value == "activity" { failed["payload"]["activity_execution_id"].clone() } else { value.clone() };
        }
        let (status, body) = finish_task(&app, &task, json!([command])).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("failed")), "{case}: {body}");
        let next = poll(&app, "worker", "workflow").await;
        assert_eq!(next["workflow_type"], if retried { "child" } else { "echo" }, "{case}: {next}");
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn a_backoff_delays_the_retried_run() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let parent = parent_with_child(&app, "delayed", json!({"retry_policy":{"max_attempts":2,"backoff_seconds":[3600]}})).await;
    let first = child_task(&app).await;
    let (status, body) = finish_task(&app, &first, fail(false)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(poll(&app, "worker", "workflow").await.is_null(), "the retry waits out its backoff");
    let events = child_events(&run_history(&app, &json!("delayed"), &parent["run_id"]).await);
    let instance = events[0]["payload"]["child_workflow_instance_id"].as_str().unwrap().to_owned();
    let (_, runs) = request(&app, "GET", &format!("/api/workflows/{instance}/runs"), Value::Null).await;
    let statuses: Vec<_> = runs["runs"].as_array().unwrap().iter().map(|run| (run["run_number"].clone(), run["status"].clone())).collect();
    assert!(statuses.contains(&(json!(2), json!("pending"))), "{runs}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_timed_out_child_is_retried_and_its_last_timeout_fails_the_parent() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let parent = parent_with_child(&app, "timed-out", json!({"retry_policy":{"max_attempts":2},"run_timeout_seconds":1})).await;
    for _ in 0..2 {
        let task = child_task(&app).await;
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        let (status, body) = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Array(vec![]))}])).await;
        assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("run_timed_out")), "{body}");
    }
    let resumed = poll(&app, "worker", "workflow").await;
    assert_eq!(resumed["workflow_type"], "echo", "{resumed}");
    let events = child_events(&run_history(&app, &json!("timed-out"), &parent["run_id"]).await);
    let failed = &events.last().unwrap()["payload"];
    assert_eq!(events.last().unwrap()["event_type"], "ChildRunFailed");
    assert_eq!((failed["child_run_number"].clone(), failed["child_status"].clone(), failed["closed_reason"].clone(), failed["failure_category"].clone()),
        (json!(2), json!("failed"), json!("timed_out"), json!("timeout")), "{failed}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_child_deadline_or_backoff_too_far_away_is_refused_not_overflowed() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "worker", json!(["echo", "child"]), json!([])).await;
    start(&app, "extreme").await;
    let task = poll(&app, "worker", "workflow").await;
    for (options, reason) in [
        (json!({"execution_timeout_seconds": i64::MAX}), "invalid_child_timeout"),
        (json!({"run_timeout_seconds": i64::MAX}), "invalid_child_timeout"),
        (json!({"retry_policy": {"max_attempts": 2, "backoff_seconds": [1, i64::MAX]}}), "invalid_child_retry_policy"),
    ] {
        let (status, body) = finish_task(&app, &task, json!([child(options.clone())])).await;
        assert_eq!((status, &body["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!(reason)), "{options}: {body}");
    }
    // The task is still open and the runtime still serves it.
    let (status, body) = finish_task(&app, &task, json!([child(json!({"run_timeout_seconds": 60}))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_child_and_its_retry_inherit_the_parents_memos_and_search_attributes() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = request(&app, "POST", "/api/search-attributes", json!({"name":"Region","type":"keyword"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    register(&app, "worker", json!(["echo", "child"]), json!([])).await;
    let (status, parent) = request(&app, "POST", "/api/workflows", json!({"workflow_id":"inheriting","workflow_type":"echo",
        "task_queue":"test","input":envelope(Payload::Array(vec![])),"memo":{"team":"ops","count":3},
        "search_attributes":{"Region":"eu"}})).await;
    assert_eq!(status, StatusCode::CREATED, "{parent}");
    let task = poll(&app, "worker", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([child(json!({"retry_policy":{"max_attempts":2}}))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let events = child_events(&run_history(&app, &json!("inheriting"), &parent["run_id"]).await);
    let instance = events[0]["payload"]["child_workflow_instance_id"].as_str().unwrap().to_owned();
    let expected = (json!({"count":3,"team":"ops"}), json!({"Region":"eu"}));
    let (_, described) = request(&app, "GET", &format!("/api/workflows/{instance}"), Value::Null).await;
    assert_eq!((described["memo"].clone(), described["search_attributes"].clone()), expected, "{described}");
    let first = child_task(&app).await;
    let (status, body) = finish_task(&app, &first, fail(false)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, described) = request(&app, "GET", &format!("/api/workflows/{instance}"), Value::Null).await;
    assert_eq!(described["run_number"], 2, "{described}");
    assert_eq!((described["memo"].clone(), described["search_attributes"].clone()), expected, "{described}");
    let (_, listed) = request(&app, "GET", &format!("/api/workflows?query={}", "Region%20%3D%20%22eu%22"), Value::Null).await;
    let ids: Vec<_> = listed["workflows"].as_array().unwrap().iter().map(|row| row["workflow_id"].clone()).collect();
    assert!(ids.contains(&json!(instance)), "{listed}");
    runtime.close().await;
    database.remove().await;
}

// #873: published PHP admits and delivers a parent's cooperative cancellation
// to a child it retried. The delivery follows the call to its current run.
#[tokio::test]
async fn a_parents_cooperative_cancellation_reaches_a_retried_child() {
    for policy in ["abandon", "try_cancel"] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let registered = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"cleanup-worker",
            "task_queue":"test","runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[],
            "capabilities":["cooperative_cancellation"]}), "1.20").await;
        assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
        register(&app, "child-worker", json!(["child"]), json!([])).await;
        let parent = start(&app, "cooperative-retried").await;
        let task = cooperative_poll(&app, "workflow").await;
        // A child cancellation policy needs a cooperative claim on protocol 1.20.
        let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete",
            task["task_id"].as_str().unwrap()), completion(&task, json!([child(json!({"retry_policy":{"max_attempts":2},
            "cancellation_policy":policy}))])), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{policy}: {body}");
        let first = poll(&app, "child-worker", "workflow").await;
        let (status, body) = finish_task(&app, &first, fail(false)).await;
        assert_eq!(status, StatusCode::OK, "{policy}: {body}");
        let requested = request(&app, "POST", "/api/workflows/cooperative-retried/cancel",
            json!({"reason":"stop the retried child","cleanup_timeout_seconds":30})).await;
        assert_eq!(requested.0, StatusCode::ACCEPTED, "{policy}: {}", requested.1);
        let pending = requested.1["cancellation_request"].clone();
        let root = cooperative_poll(&app, "workflow").await;
        let delivered = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/deliver-cancellation",
            root["task_id"].as_str().unwrap()), json!({"lease_owner":root["lease_owner"],
            "workflow_task_attempt":root["workflow_task_attempt"],"request_id":pending["request_id"],"sequence":1,
            "call_kind":"child"}), "1.20").await;
        assert_eq!(delivered.0, StatusCode::OK, "{policy}: {}", delivered.1);
        let (status, body) = finish_task(&app, &root, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("cancelled")), "{policy}: {body}");
        let events = run_history(&app, &parent["workflow_id"], &parent["run_id"]).await;
        let kinds: Vec<_> = events.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap().to_owned())
            .filter(|kind| kind.starts_with("Child") || kind.contains("Cancel")).collect();
        let mut expected = vec!["ChildWorkflowScheduled", "ChildRunStarted", "ChildRunStarted", "CooperativeCancellationRequested"];
        if policy == "try_cancel" {
            expected.push("ChildCancellationRequested");
        }
        expected.extend(["CooperativeCancellationDelivered", "WorkflowCancelled"]);
        assert_eq!(kinds, expected, "{policy}");
        // The retry run, not the failed first run, takes a requested child cancellation.
        let retry = child_events(&events)[2]["payload"].clone();
        let retry_history = run_history(&app, &retry["child_workflow_instance_id"], &retry["child_workflow_run_id"]).await;
        let requested_child = retry_history.as_array().unwrap().iter().any(|event| event["event_type"] == "CooperativeCancellationRequested");
        assert_eq!(requested_child, policy == "try_cancel", "{policy}: {retry_history}");
        runtime.close().await;
        database.remove().await;
    }
}

// server#1473: a child captures its namespace's workflow timeout limits at its
// first start. A retry reuses that effective policy even after the namespace
// setting changes, and ChildWorkflowScheduled keeps the authored options.
#[tokio::test]
async fn a_retried_child_keeps_the_namespace_timeout_it_captured_at_its_first_start() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let namespace = "/api/namespaces/default";
    let run = "max_workflow_run_timeout_seconds";
    assert_eq!(request(&app, "PUT", namespace, json!({(run):900})).await.0, StatusCode::OK);
    let parent = parent_with_child(&app, "bounded-retry", json!({"retry_policy":{"max_attempts":2,"backoff_seconds":[0]}})).await;
    assert_eq!(request(&app, "PUT", namespace, json!({(run):600})).await.0, StatusCode::OK);
    let first = child_task(&app).await;
    let (status, body) = finish_task(&app, &first, fail(false)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let events = child_events(&run_history(&app, &json!("bounded-retry"), &parent["run_id"]).await);
    let kinds: Vec<_> = events.iter().map(|event| event["event_type"].clone()).collect();
    assert_eq!(kinds, [json!("ChildWorkflowScheduled"), json!("ChildRunStarted"), json!("ChildRunStarted")]);
    let (scheduled, started, retry) = (&events[0]["payload"], &events[1]["payload"], &events[2]["payload"]);
    assert!(scheduled["timeout_policy"]["run_timeout_seconds"].is_null(), "{scheduled}");
    assert_eq!(started["run_timeout_seconds"], 900, "{started}");
    assert_eq!(started["workflow_timeout_limits"]["run"]["effective_seconds"], 900, "{started}");
    assert_eq!(retry["child_run_number"], 2, "{retry}");
    assert_eq!(retry["run_timeout_seconds"], 900, "{retry}");
    assert!(retry["run_deadline_at"].is_string(), "{retry}");
    runtime.close().await;
    database.remove().await;
}

// Server #2090: continued runs of a child workflow must not consume the child
// call's retry attempts; only actual retries count against max_attempts.
#[tokio::test]
async fn continued_runs_of_a_child_do_not_consume_retry_attempts() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let parent = parent_with_child(
        &app,
        "continued-retry",
        json!({"retry_policy":{"max_attempts":3,"backoff_seconds":[0]}}),
    )
    .await;

    // Continue as new three times (runs 1 -> 2 -> 3 -> 4): none is a retry.
    for _ in 0..3 {
        let task = child_task(&app).await;
        let (status, body) = finish_task(
            &app,
            &task,
            json!([{"type":"continue_as_new","arguments":envelope(Payload::Array(vec![]))}]),
        )
        .await;
        assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{body}");
    }

    // Fail twice (runs 4 and 5): both must retry as retry_attempt 2 and 3.
    for expected_retry in [2, 3] {
        let task = child_task(&app).await;
        let (status, body) = finish_task(&app, &task, fail(false)).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("failed")), "{body}");
        let events = child_events(&run_history(&app, &json!("continued-retry"), &parent["run_id"]).await);
        let started = events.last().unwrap();
        assert_eq!(started["event_type"], "ChildRunStarted", "{events:?}");
        assert_eq!(started["payload"]["retry_attempt"], expected_retry, "{started}");
    }

    // Complete on retry attempt 3 (run 6) and resume parent.
    let final_child = child_task(&app).await;
    let (status, body) = finish_task(
        &app,
        &final_child,
        json!([{"type":"complete_workflow","result":envelope(Payload::Array(vec![]))}]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = poll(&app, "worker", "workflow").await;
    assert_eq!(resumed["workflow_type"], "echo", "{resumed}");
    let events = child_events(&run_history(&app, &json!("continued-retry"), &parent["run_id"]).await);
    let completed = events.last().unwrap();
    assert_eq!(
        (&completed["event_type"], &completed["payload"]["child_run_number"]),
        (&json!("ChildRunCompleted"), &json!(6)),
        "{completed}"
    );
    runtime.close().await;
    database.remove().await;
}
