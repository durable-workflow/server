//! Server #2195: a workflow that waits inside a cancellation scope hears of its
//! run's cancellation whichever way it comes, because every way passes the
//! request on to the open scopes.
use super::service_call_cancellation as nexus;
use super::*;

async fn call(app: &Router, namespace: &str, task: &Value, route: &str, extra: Value) -> Value {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    for (field, value) in extra.as_object().unwrap() {
        body[field] = value.clone();
    }
    let path = format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap());
    let (status, answer) = namespaces::scoped(app, namespace, "POST", &path, body).await;
    assert_eq!(status, StatusCode::OK, "{route}: {answer}");
    answer
}

/// The waiting workflow's side: its namespace, worker and queue.
type Waiter = (&'static str, &'static str, &'static str);
const KID: Waiter = ("default", "kid-worker", "kids");
const INVOICE: Waiter = (nexus::BILLING, "invoice-worker", "invoices");
const MAIN: Waiter = ("default", "main-worker", "test");

async fn waits_in_scope(app: &Router, (namespace, worker, queue): Waiter) -> Value {
    let task = nexus::claim(app, namespace, worker, queue).await;
    let scope = call(app, namespace, &task, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await["scope_id"].clone();
    call(app, namespace, &task, "complete",
        json!({"commands": [{"type": "start_timer", "delay_seconds": 3600, "cancellation_scope_id": scope}]})).await;
    json!({"workflow_id": task["workflow_id"], "run_id": task["run_id"], "scope": scope})
}

/// The workflow gets the cancellation at its wait and ends with it.
async fn hears_of_it(app: &Router, (namespace, worker, queue): Waiter, run: &Value, way: &str) {
    let task = nexus::claim(app, namespace, worker, queue).await;
    assert_eq!(task["run_id"], run["run_id"], "{way}: {task}");
    let requests = in_history(app, namespace, run, "CancellationScopeRequested").await;
    assert_eq!(requests.len(), 1, "{way}: the open scope has the request");
    for route in ["prepare", "deliver"] {
        call(app, namespace, &task, &format!("cancellation-scopes/{route}"),
            json!({"scope_id": run["scope"], "request_id": requests[0]["request_id"], "sequence": 2, "call_kind": "timer"})).await;
    }
    call(app, namespace, &task, "complete", json!({"commands": [{"type": "fail_workflow", "exception_type": "Cancelled",
        "message": "cancelled", "failure": {"interruption": "cancellation"}}]})).await;
    let closed = in_history(app, namespace, run, "WorkflowCancelled").await;
    assert_eq!((&closed[0]["closed_reason"], &closed[0]["cancellation_cleanup"]["outcome"]), (&json!("cancelled"), &json!("completed")), "{way}");
}

async fn in_history(app: &Router, namespace: &str, run: &Value, kind: &str) -> Vec<Value> {
    let path = format!("/api/workflows/{}/runs/{}/history", run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap());
    let (status, body) = namespaces::scoped(app, namespace, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["events"].as_array().unwrap().iter().filter(|event| event["event_type"] == kind).map(|event| event["payload"].clone()).collect()
}

fn child(scope: Option<&Value>, close: &str) -> Value {
    let mut command = json!({"type": "start_child_workflow", "workflow_type": "child", "queue": "kids", "arguments": envelope(Payload::Array(vec![])),
        "cancellation_policy": "wait_cancellation_completed", "parent_close_policy": close});
    if let Some(scope) = scope {
        command["cancellation_scope_id"] = scope.clone();
    }
    command
}

async fn cancels(app: &Router, workflow: &str) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/cancel"), json!({"reason": "Sold out"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["cancellation_request"]["request_id"].clone()
}

/// Gives a run its cancellation at the step it waits for, which asks a child.
async fn asks(app: &Router, (namespace, worker, queue): Waiter, request_id: &Value, kind: &str) {
    let task = nexus::claim(app, namespace, worker, queue).await;
    let answer = call(app, namespace, &task, "deliver-cancellation", json!({"request_id": request_id, "sequence": 1, "call_kind": kind})).await;
    assert_eq!((&answer["delivered"], &answer["claim_released"]), (&json!(false), &json!(true)), "it waits for the other run: {answer}");
}

/// The run that asked goes on when the other one has closed, and ends.
async fn ends(app: &Router, (namespace, worker, queue): Waiter) {
    let task = nexus::claim(app, namespace, worker, queue).await;
    call(app, namespace, &task, "complete", json!({"commands": [{"type": "complete_workflow", "result": envelope(Payload::Null)}]})).await;
}

#[tokio::test]
async fn a_workflow_in_a_scope_hears_of_its_cancellation_whichever_way_it_comes() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    nexus::billing_catalog(&app).await;
    for ((namespace, worker, queue), kind) in [(MAIN, "echo"), (KID, "child"), (INVOICE, "invoice")] {
        nexus::register_worker(&app, namespace, worker, queue, kind, nexus::nexus_capable()).await;
    }
    let first = |workflow: &'static str| {
        let app = app.clone();
        async move {
            start(&app, workflow).await;
            nexus::claim(&app, MAIN.0, MAIN.1, MAIN.2).await
        }
    };

    let task = first("parent").await;
    call(&app, "default", &task, "complete", json!({"commands": [child(None, "abandon")]})).await;
    let run = waits_in_scope(&app, KID).await;
    asks(&app, MAIN, &cancels(&app, "parent").await, "child").await;
    hears_of_it(&app, KID, &run, "through the parent").await;
    ends(&app, MAIN).await;

    let task = first("grandparent").await;
    call(&app, "default", &task, "complete", json!({"commands": [child(None, "abandon")]})).await;
    let middle = nexus::claim(&app, KID.0, KID.1, KID.2).await;
    call(&app, "default", &middle, "complete", json!({"commands": [child(None, "abandon")]})).await;
    let run = waits_in_scope(&app, KID).await;
    asks(&app, MAIN, &cancels(&app, "grandparent").await, "child").await;
    let passed_on = in_history(&app, "default", &middle, "CooperativeCancellationRequested").await[0]["workflow_command_id"].clone();
    asks(&app, KID, &passed_on, "child").await;
    hears_of_it(&app, KID, &run, "through the grandparent").await;
    ends(&app, KID).await;
    ends(&app, MAIN).await;

    let task = first("closing").await;
    call(&app, "default", &task, "complete", json!({"commands": [child(None, "request_cancellation"), {"type": "start_timer", "delay_seconds": 1}]})).await;
    let run = waits_in_scope(&app, KID).await;
    ends(&app, MAIN).await;
    hears_of_it(&app, KID, &run, "by the parent close policy").await;

    let task = first("scoping").await;
    let scope = call(&app, "default", &task, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await["scope_id"].clone();
    call(&app, "default", &task, "complete", json!({"commands": [child(Some(&scope), "abandon"), {"type": "start_timer", "delay_seconds": 1}]})).await;
    let run = waits_in_scope(&app, KID).await;
    let task = nexus::claim(&app, MAIN.0, MAIN.1, MAIN.2).await;
    call(&app, "default", &task, "complete", json!({"commands": [{"type": "request_scope_cancellation", "scope_id": scope, "reason": "too slow"}]})).await;
    let requested = in_history(&app, "default", &task, "CancellationScopeRequested").await[0]["request_id"].clone();
    let task = nexus::claim(&app, MAIN.0, MAIN.1, MAIN.2).await;
    let boundary = json!({"scope_id": scope, "request_id": requested, "sequence": 2, "call_kind": "child"});
    call(&app, "default", &task, "cancellation-scopes/prepare", boundary.clone()).await;
    let path = format!("/api/worker/workflow-tasks/{}/cancellation-scopes/deliver", task["task_id"].as_str().unwrap());
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    body.as_object_mut().unwrap().extend(boundary.as_object().unwrap().clone());
    let (_, waiting) = namespaces::scoped(&app, "default", "POST", &path, body).await;
    assert_eq!((&waiting["delivered"], &waiting["claim_released"]), (&json!(false), &json!(false)), "it waits for the child: {waiting}");
    call(&app, "default", &task, "fail", json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "the child is still open"}})).await;
    hears_of_it(&app, KID, &run, "from a cancelled scope").await;
    ends(&app, MAIN).await;

    let task = first("caller").await;
    call(&app, "default", &task, "complete", json!({"commands": [nexus::call_command("invoice", "caller-key")]})).await;
    let run = waits_in_scope(&app, INVOICE).await;
    asks(&app, MAIN, &cancels(&app, "caller").await, "service_operation").await;
    hears_of_it(&app, INVOICE, &run, "through a service call").await;
    ends(&app, MAIN).await;

    let (status, created) = request(&app, "POST", "/api/schedules", json!({"schedule_id": "every-second",
        "spec": {"intervals": [{"every": "PT1S"}], "timezone": "UTC"}, "overlap_policy": "cancel_other", "jitter_seconds": 0,
        "action": {"workflow_type": "child", "task_queue": "kids"}})).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let run = waits_in_scope(&app, KID).await;
    hears_of_it(&app, KID, &run, "by a schedule that cancels the other run").await;
    runtime.close().await;
    database.remove().await;
}
