use super::*;

// Server #1920: query and update-validation tasks carry each history event's
// `namespace`, as workflow tasks do. SDK scope replay checks every event's
// namespace against the run's once the history opens a cancellation scope.

const PROTOCOL: &str = "1.20";
const WORKFLOW: &str = "scoped-reads";

fn int_contract(name: &str) -> Value {
    json!({"name":name,"parameters":[{"name":"value","type":"int","required":true,"variadic":false,
        "default_available":false,"allows_null":false}]})
}

async fn register_reader(app: &Router) {
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id":"reader","task_queue":"test",
        "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":["act"],
        "capabilities":["cooperative_cancellation","query_tasks","workflow_updates","update_validation_tasks"],
        "workflow_command_contracts":{"echo":{"queries":["state"],"query_contracts":[{"name":"state","parameters":[]}],"signals":["go"],"signal_contracts":[{"name":"go","parameters":[]}],
            "updates":["approve_me"],"update_contracts":[int_contract("approve_me")],"update_validators":["approve_me"]}}}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn workflow_task(app: &Router) -> Value {
    let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"reader","task_queue":"test","timeout_seconds":5}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["task"]["task_kind"], "workflow", "{body}");
    body["task"].clone()
}

/// A run whose first task opened a scope and scheduled an activity in it,
/// so the scope is still open and no workflow task is pending.
async fn scoped_run(app: &Router) -> Value {
    register_reader(app).await;
    let started = start(app, WORKFLOW).await;
    let first = workflow_task(app).await;
    let (status, opened) = request_protocol(app, "POST",
        &format!("/api/worker/workflow-tasks/{}/cancellation-scopes/open", first["task_id"].as_str().unwrap()),
        json!({"lease_owner":first["lease_owner"],"workflow_task_attempt":first["workflow_task_attempt"],
            "sequence":1,"parent_scope_id":"root"}), PROTOCOL).await;
    assert_eq!((status, &opened["opened"]), (StatusCode::OK, &json!(true)), "{opened}");
    let scope = opened["scope_id"].as_str().unwrap();
    let (status, body) = request_protocol(app, "POST",
        &format!("/api/worker/workflow-tasks/{}/complete", first["task_id"].as_str().unwrap()),
        completion(&first, json!([{"type":"schedule_activity","activity_type":"act","queue":"test",
            "cancellation_scope_id":scope,"arguments":envelope(Payload::Array(vec![]))}])), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    started
}

/// Every event names the run's namespace, and the history opens a scope.
fn assert_scoped_events_carry_namespace(task: &Value) {
    let events = task["history_events"].as_array().unwrap();
    assert!(events.iter().any(|event| event["event_type"] == "CancellationScopeOpened"), "{task}");
    for event in events {
        assert_eq!(event["namespace"], "default", "{event}");
    }
}

/// The read task's events equal the same events of a later workflow task.
async fn assert_matches_workflow_task_history(app: &Router, read: &Value) {
    let read = read["history_events"].as_array().unwrap();
    let task = workflow_task(app).await;
    let full = task["history_events"].as_array().unwrap();
    assert!(full.len() > read.len(), "the workflow task adds the event that woke it: {task}");
    assert_eq!(&full[..read.len()], read.as_slice());
}

#[tokio::test]
async fn a_query_on_a_run_with_an_open_scope_carries_each_events_namespace() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = scoped_run(&app).await;
    let run = started["run_id"].as_str().unwrap().to_owned();
    let query = {
        let app = app.clone();
        let path = format!("/api/workflows/{WORKFLOW}/runs/{run}/query/state");
        tokio::spawn(async move { request(&app, "POST", &path, json!({"input":envelope(Payload::Array(vec![]))})).await })
    };
    let claim = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let task = poll(&app, "reader", "query").await;
            if !task.is_null() {
                break task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("the query is admitted");
    assert_eq!(claim["namespace"], "default", "{claim}");
    assert_scoped_events_carry_namespace(&claim);
    let (status, body) = request(&app, "POST",
        &format!("/api/worker/query-tasks/{}/complete", claim["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":claim["lease_owner"],"query_task_attempt":claim["query_task_attempt"],
            "result_envelope":envelope(Payload::Long(1))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(query.await.unwrap().0, StatusCode::OK);

    let (status, body) = request(&app, "POST", &format!("/api/workflows/{WORKFLOW}/runs/{run}/signal/go"),
        json!({"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_matches_workflow_task_history(&app, &claim).await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_update_validation_on_a_run_with_an_open_scope_carries_each_events_namespace() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    scoped_run(&app).await;
    let update = {
        let app = app.clone();
        tokio::spawn(async move {
            request(&app, "POST", &format!("/api/workflows/{WORKFLOW}/update/approve_me"),
                json!({"input":envelope(Payload::Array(vec![Payload::Long(1)])),"request_id":"scoped-update"})).await
        })
    };
    let (status, body) = request(&app, "POST", "/api/worker/update-validation-tasks/poll",
        json!({"worker_id":"reader","task_queue":"test","timeout_seconds":5})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["poll_status"], "leased", "{body}");
    let task = body["task"].clone();
    assert_scoped_events_carry_namespace(&task);
    // The export keeps its own event shape: the bundle names the namespace once.
    let exported = task["history_export"]["history_events"].as_array().unwrap();
    assert_eq!(exported.len(), task["history_events"].as_array().unwrap().len(), "{task}");
    assert!(exported.iter().all(|event| event.get("namespace").is_none()), "{task}");
    let (status, body) = request(&app, "POST",
        &format!("/api/worker/update-validation-tasks/{}/approve", task["update_validation_task_id"].as_str().unwrap()),
        json!({"lease_owner":"reader","update_validation_attempt":1})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert_matches_workflow_task_history(&app, &task).await;
    update.abort();
    runtime.close().await;
    database.remove().await;
}

// Server #1922: an activity continuation's history names each event's
// namespace too, so an SDK can replay the run's scopes from it.
#[tokio::test]
async fn an_activity_continuation_on_a_run_with_an_open_scope_carries_each_events_namespace() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    scoped_run(&app).await;
    let (status, body) = request_protocol(&app, "POST", "/api/worker/activity-tasks/poll",
        json!({"worker_id":"reader","task_queue":"test","timeout_seconds":5}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let activity = body["task"].clone();
    assert!(activity.is_object(), "{body}");
    let (status, history) = request_protocol(&app, "POST",
        &format!("/api/worker/activity-tasks/{}/continuation/history", activity["task_id"].as_str().unwrap()),
        json!({"lease_owner":"reader","activity_attempt_id":activity["activity_attempt_id"]}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["continuation"]["eligible"], true, "{history}");
    assert_eq!(history["namespace"], "default", "{history}");
    assert_scoped_events_carry_namespace(&history);

    let (status, body) = request_protocol(&app, "POST",
        &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":"reader",
            "result":envelope(Payload::Long(1))}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_matches_workflow_task_history(&app, &history).await;
    runtime.close().await;
    database.remove().await;
}
