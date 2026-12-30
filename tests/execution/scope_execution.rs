use super::*;

// Server #1800: workflow code requests a cancellation scope's cancellation
// with `request_scope_cancellation`, and delivery reaches the scope's
// activities, timers and child workflows. Advertised as
// `server_capabilities.cancellation_scopes` version 1.

pub(super) const PROTOCOL: &str = "1.20";

async fn scoped_app(database: &TestDatabase) -> Router {
    router(database.open().await.unwrap())
}

pub(super) async fn register_scope_workers(app: &Router) {
    for (worker, queue, workflows) in [("scope-worker", "test", json!(["echo"])), ("child-worker", "kids", json!(["child"]))] {
        let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": worker, "task_queue": queue,
            "runtime": "php", "supported_workflow_types": workflows, "supported_activity_types": ["act"],
            "capabilities": ["cooperative_cancellation"]}), PROTOCOL).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
}

pub(super) async fn claim(app: &Router, worker: &str, queue: &str) -> Value {
    let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": worker, "task_queue": queue, "timeout_seconds": 0}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// The next task, once the Server's timer pass has made it.
pub(super) async fn claim_soon(app: &Router) -> Value {
    for _ in 0..50 {
        let task = claim(app, "scope-worker", "test").await;
        if task.is_object() {
            return task;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Value::Null
}

fn owned(task: &Value, extra: Value) -> Value {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

pub(super) async fn task_call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()),
        owned(task, extra), PROTOCOL).await
}

pub(super) async fn open_scope(app: &Router, task: &Value, sequence: i64, parent: &str) -> String {
    let (status, body) = task_call(app, task, "cancellation-scopes/open", json!({"sequence": sequence, "parent_scope_id": parent})).await;
    assert_eq!((status, &body["opened"]), (StatusCode::OK, &json!(true)), "{body}");
    body["scope_id"].as_str().unwrap().to_owned()
}

pub(super) async fn complete(app: &Router, task: &Value, commands: Value) -> (StatusCode, Value) {
    task_call(app, task, "complete", json!({"commands": commands})).await
}

pub(super) fn activity(scope: &str) -> Value {
    json!({"type": "schedule_activity", "activity_type": "act", "queue": "test", "cancellation_scope_id": scope,
        "arguments": envelope(Payload::Array(vec![]))})
}

pub(super) fn timer(scope: &str) -> Value {
    json!({"type": "start_timer", "delay_seconds": 3600, "cancellation_scope_id": scope})
}

pub(super) fn child(scope: &str, policy: &str) -> Value {
    json!({"type": "start_child_workflow", "workflow_type": "child", "queue": "kids", "cancellation_policy": policy,
        "arguments": envelope(Payload::Array(vec![Payload::Long(1)])), "cancellation_scope_id": scope})
}

pub(super) fn cancel(scope: &str) -> Value {
    json!({"type": "request_scope_cancellation", "scope_id": scope, "reason": "customer withdrew", "cleanup_timeout_seconds": 300})
}

pub(super) fn events_of<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

/// History event ids by type, from the export bundle.
async fn ids(app: &Router, workflow: &Value, run: &Value, kind: &str) -> Vec<Value> {
    let (status, bundle) = request(app, "GET", &format!("/api/workflows/{}/runs/{}/history/export",
        workflow.as_str().unwrap(), run.as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    bundle["history_events"].as_array().unwrap().iter().filter(|event| event["type"] == kind).map(|event| event["id"].clone()).collect()
}

pub(super) fn boundary(scope: &str, request: &Value, sequence: i64, kind: &str) -> Value {
    json!({"scope_id": scope, "request_id": request, "sequence": sequence, "call_kind": kind})
}

/// The scope's request from its step event.
pub(super) fn requested(history: &Value) -> Value {
    let step = events_of(history, "ScopeCancellationRequested");
    assert_eq!(step.len(), 1, "{history}");
    step[0]["payload"].clone()
}

/// Discovery: the version 1 block and the command, on registration.
#[tokio::test]
async fn scope_execution_is_advertised() {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "scope-worker", "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": [],
        "capabilities": ["cooperative_cancellation"]}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let capabilities = &body["server_capabilities"];
    assert_eq!(capabilities["cancellation_scopes"], json!({"supported": true, "version": 1, "minimum_protocol_version": "1.20",
        "worker_capability": "cooperative_cancellation", "request_command": "request_scope_cancellation",
        "routes": ["open", "checkpoint", "prepare", "deliver"], "checkpoint_local_activities": true, "late_delivery": true, "member_kinds": ["activity", "timer", "child_workflow", "local_activity", "signal_wait", "condition_wait"],
        "refused_member_kinds": [],
        "delivery_call_kinds": ["activity", "local_activity", "timer", "condition", "signal", "child", "parallel", "selection_handle"],
        "activity_cancellation_policies": ["try_cancel", "wait_cancellation_completed", "abandon"],
        "child_cancellation_policies": ["try_cancel", "wait_cancellation_completed", "abandon"],
        "child_request_context": "durable-workflow.cancellation-context/v1", "competing_roots": "conflict_recorded"}));
    assert!(capabilities["supported_workflow_task_commands"].as_array().unwrap().contains(&json!("request_scope_cancellation")));
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["capabilities"]["cancellation_scopes"], true, "{info}");
    assert_eq!(info["worker_protocol"]["server_capabilities"]["cancellation_scopes"], capabilities["cancellation_scopes"], "{info}");
}

/// The acceptance path: a scope holds an activity, a timer and a child;
/// workflow code cancels it, delivery reaches all three, and the parent
/// continues at the next authored sequence.
#[tokio::test]
async fn a_cancelled_scope_reaches_its_activity_timer_and_child_and_the_parent_continues() {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let run = start(&app, "scope-execution").await;
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let (status, completed) = complete(&app, &first, json!([activity(&scope), timer(&scope), child(&scope, "try_cancel"), cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let step = requested(&history);
    assert_eq!((step["sequence"].clone(), step["scope_id"].clone(), step["request_outcome"].clone(), step["reason"].clone(),
        step["cleanup_timeout_seconds"].clone(), step["schema"].clone()),
        (json!(5), json!(scope), json!("accepted"), json!("customer withdrew"), json!(300),
            json!("durable-workflow.scope-cancellation-request/v1")));
    let request = events_of(&history, "CancellationScopeRequested");
    assert_eq!(request.len(), 1);
    let request = request[0];
    assert_eq!((ids(&app, &run["workflow_id"], &run["run_id"], "CancellationScopeRequested").await[0].clone(),
        request["payload"]["parent_scope_id"].clone(), request["payload"]["request_id"].clone()),
        (step["request_history_event_id"].clone(), Value::Null, step["request_id"].clone()));
    let context = &request["payload"]["cancellation"];
    assert_eq!(context["schema"], "durable-workflow.scoped-cancellation-context/v1");
    assert_eq!((context["root_context"]["requester"].clone(), context["root_context"]["source"].clone(),
        context["root_context"]["root_request_id"].clone(), context["lineage"][0]["scope_id"].clone()),
        (json!({"type": "workflow", "id": "scope-execution", "label": "Workflow"}), json!("workflow"), step["request_id"].clone(), json!(scope)));
    let scheduled = events_of(&history, "ChildWorkflowScheduled");
    assert_eq!((scheduled[0]["payload"]["cancellation_scope_id"].clone(), events_of(&history, "ChildRunStarted")[0]["payload"]["cancellation_scope_id"].clone()),
        (json!(scope), json!(scope)));

    // The completion left the parent a task to deliver the request.
    let resume = claim(&app, "scope-worker", "test").await;
    assert!(completed["created_task_ids"].as_array().unwrap().contains(&resume["task_id"]), "{completed} {resume}");
    let child_run = scheduled[0]["payload"]["child_workflow_run_id"].clone();
    let at = boundary(&scope, &step["request_id"], 4, "child");
    let (status, prepared) = task_call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let preparation = &events_of(&history, "CancellationScopeDeliveryPrepared")[0]["payload"];
    let members = &preparation["child_members"];
    assert_eq!(members.as_array().map(Vec::len), Some(1), "{preparation}");
    assert_eq!((members[0]["sequence"].clone(), members[0]["child_workflow_run_id"].clone(), members[0]["cancellation_policy"].clone()),
        (json!(4), child_run.clone(), json!("try_cancel")));
    assert!(members[0]["descriptor_hash"].as_str().is_some_and(|hash| hash.len() == 64));
    assert_eq!((preparation["activity_members"].as_array().map(Vec::len), preparation["timer_members"].as_array().map(Vec::len)),
        (Some(1), Some(1)));

    let (status, delivered) = task_call(&app, &resume, "cancellation-scopes/deliver", at.clone()).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert_eq!(delivered["activity_cancellations"][0]["fenced"], true, "{delivered}");
    assert_eq!(delivered["timer_cancellations"][0]["fenced"], true, "{delivered}");
    let receipt = &delivered["child_cancellations"][0];
    assert_eq!((receipt["child_workflow_run_id"].clone(), receipt["policy"].clone(), receipt["ready"].clone()),
        (child_run.clone(), json!("try_cancel"), json!(true)), "{delivered}");

    // The child holds a v1 request under the scope's root, with a task.
    let child_history = run_history(&app, &json!(scheduled[0]["payload"]["child_workflow_instance_id"]), &child_run).await;
    let child_request = events_of(&child_history, "CooperativeCancellationRequested");
    assert_eq!(child_request.len(), 1, "{child_history}");
    let child_context = &child_request[0]["payload"]["cancellation"];
    assert_eq!((child_context["schema"].clone(), child_context["root_request_id"].clone(), child_context["parent_request_id"].clone(),
        child_context["request_id"].clone()),
        (json!("durable-workflow.cancellation-context/v1"), step["request_id"].clone(), step["request_id"].clone(), receipt["request_id"].clone()));
    assert_eq!(child_context["lineage"].as_array().map(Vec::len), Some(2));
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let parent_receipt = &events_of(&history, "ChildCancellationRequested")[0]["payload"];
    assert_eq!((parent_receipt["request_outcome"].clone(), parent_receipt["cancellation_scope"]["schema"].clone()),
        (json!("accepted"), json!("durable-workflow.scoped-child-cancellation/v1")));
    assert!(events_of(&history, "ActivityCancelled").len() == 1 && events_of(&history, "TimerCancelled").len() == 1);

    // A repeated delivery answers the same receipts and writes nothing.
    let count = history.as_array().unwrap().len();
    let (status, again) = task_call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &again["history_event_id"]), (StatusCode::OK, &delivered["history_event_id"]), "{again}");
    assert_eq!(again["child_cancellations"], delivered["child_cancellations"]);
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await.as_array().unwrap().len(), count);

    // The parent continues at the next authored sequence.
    let (status, body) = complete(&app, &resume, json!([{"type": "record_side_effect", "result": envelope(Payload::Long(7))},
        {"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events_of(&history, "SideEffectRecorded")[0]["payload"]["sequence"], 6, "{history}");
    assert_eq!(events_of(&history, "WorkflowCompleted").len(), 1);
}

#[tokio::test]
async fn a_scope_request_is_refused_before_anything_is_written() {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let run = start(&app, "scope-refusals").await;
    let task = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &task, 1, "root").await;
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await.as_array().unwrap().len();
    let cases = vec![
        (json!({"type": "request_scope_cancellation", "scope_id": scope, "extra": 1}), StatusCode::UNPROCESSABLE_ENTITY, "invalid_scope_cancellation_request"),
        (json!({"type": "request_scope_cancellation", "scope_id": scope, "cleanup_timeout_seconds": 0}), StatusCode::UNPROCESSABLE_ENTITY, "invalid_scope_cancellation_request"),
        (json!({"type": "request_scope_cancellation", "scope_id": scope, "reason": "x".repeat(1001)}), StatusCode::UNPROCESSABLE_ENTITY, "invalid_scope_cancellation_request"),
        (json!({"type": "request_scope_cancellation"}), StatusCode::UNPROCESSABLE_ENTITY, "invalid_scope_cancellation_request"),
        (json!({"type": "request_scope_cancellation", "scope_id": "root"}), StatusCode::CONFLICT, "root_scope_requires_run_cancellation"),
        (json!({"type": "request_scope_cancellation", "scope_id": "missing"}), StatusCode::CONFLICT, "operation_scope_not_recorded"),
        (json!({"type": "request_scope_cancellation", "scope_id": scope, "cancellation_scope_id": scope}), StatusCode::CONFLICT, "invalid_cancellation_scope_command"),
    ];
    // Server #1808: a scoped `abandon` activity is admitted, but still needs
    // the finite schedule-to-close lifetime every abandoned activity needs.
    let mut abandoned = activity(&scope);
    abandoned["cancellation_policy"] = json!("abandon");
    let (answered, body) = published_schemas::refusing("abandon without schedule_to_close_timeout",
        complete(&app, &task, json!([abandoned]))).await;
    assert_eq!(answered, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body["errors"]["commands.0.schedule_to_close_timeout"].is_array(), "{body}");
    for (command, status, reason) in cases {
        let (answered, body) = complete(&app, &task, json!([command])).await;
        assert_eq!((answered, body["reason"].as_str()), (status, Some(reason)), "{command} {body}");
    }
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await.as_array().unwrap().len(), before);
}

/// A second request keeps the first, and a run cancellation that reaches a
/// directly cancelled scope records a conflict instead of failing.
#[tokio::test]
async fn a_cancelled_scope_keeps_its_request_and_records_a_competing_root() {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let run = start(&app, "scope-conflict").await;
    let first = claim(&app, "scope-worker", "test").await;
    let outer = open_scope(&app, &first, 1, "root").await;
    let inner = open_scope(&app, &first, 2, &outer).await;
    let (status, body) = complete(&app, &first, json!([timer(&outer), timer(&inner), cancel(&inner)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = claim(&app, "scope-worker", "test").await;
    let (status, body) = complete(&app, &second, json!([cancel(&inner)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The workflow goes on after a repeated request (Server #2100).
    assert_eq!(body["created_task_ids"].as_array().map(Vec::len), Some(1), "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let steps = events_of(&history, "ScopeCancellationRequested");
    assert_eq!((steps[0]["payload"]["sequence"].clone(), steps[1]["payload"]["sequence"].clone()), (json!(5), json!(6)));
    assert_eq!((steps[1]["payload"]["request_outcome"].clone(), steps[1]["payload"]["request_id"].clone()),
        (json!("existing"), steps[0]["payload"]["request_id"].clone()));

    // The run's request reaches the outer scope and conflicts at the inner.
    let (status, body) = request(&app, "POST", &format!("/api/workflows/scope-conflict/runs/{}/cancel",
        run["run_id"].as_str().unwrap()), json!({"reason": "shutting down", "cleanup_timeout_seconds": 300})).await;
    assert!(status.is_success(), "{status} {body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let conflicts = events_of(&history, "CancellationScopeRequestConflicted");
    assert_eq!(conflicts.len(), 1, "{history}");
    let conflict = &conflicts[0]["payload"];
    assert_eq!((conflict["scope_id"].clone(), conflict["parent_scope_id"].clone(), conflict["reason"].clone(),
        conflict["accepted_cancellation"]["root_context"]["root_request_id"].clone()),
        (json!(inner), json!(outer), json!("cancellation_root_conflict"), steps[0]["payload"]["request_id"].clone()));
    assert_eq!(events_of(&history, "CancellationScopeRequested").len(), 2);

    // Preparing the outer scope freezes the inner one through the conflict.
    let resume = claim(&app, "scope-worker", "test").await;
    let outer_request = events_of(&history, "CancellationScopeRequested").into_iter()
        .find(|event| event["payload"]["scope_id"] == json!(outer)).unwrap()["payload"]["request_id"].clone();
    let at = boundary(&outer, &outer_request, 3, "timer");
    let (status, prepared) = task_call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let preparation = &events_of(&history, "CancellationScopeDeliveryPrepared")[0]["payload"];
    assert_eq!(preparation["descendant_members"][0]["propagation_history_event_id"],
        ids(&app, &run["workflow_id"], &run["run_id"], "CancellationScopeRequestConflicted").await[0], "{preparation}");
    let (status, delivered) = task_call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert_eq!(delivered["timer_cancellations"].as_array().map(Vec::len), Some(2), "{delivered}");
}

/// A child that waits for its cancellation holds the delivery until it
/// closes; the next delivery records its resolution.
#[tokio::test]
async fn a_waited_child_holds_delivery_until_it_closes() {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let run = start(&app, "scope-waited-child").await;
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let (status, body) = complete(&app, &first, json!([child(&scope, "wait_cancellation_completed"), cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let step = requested(&history);
    let resume = claim(&app, "scope-worker", "test").await;
    let at = boundary(&scope, &step["request_id"], 2, "child");
    let (status, prepared) = task_call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    let (status, held) = task_call(&app, &resume, "cancellation-scopes/deliver", at.clone()).await;
    assert_eq!((status, &held["delivered"], &held["reason"]),
        (StatusCode::CONFLICT, &json!(false), &json!("cancellation_scope_child_completion_not_established")), "{held}");
    assert_eq!(held["child_cancellations"][0]["ready"], false, "{held}");

    // The child honours the request and closes.
    let child_task = claim(&app, "child-worker", "kids").await;
    let (status, body) = complete(&app, &child_task, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(2))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, delivered) = task_call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let receipt = &delivered["child_cancellations"][0];
    assert_eq!(receipt["ready"], true, "{delivered}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let resolved = events_of(&history, "ChildCancellationResolved");
    assert_eq!(resolved.len(), 1, "{history}");
    // The child's own outcome, whatever it made of the request.
    let child = events_of(&history, "ChildWorkflowScheduled")[0]["payload"].clone();
    let child_history = run_history(&app, &child["child_workflow_instance_id"], &child["child_workflow_run_id"]).await;
    let terminal = child_history.as_array().unwrap().last().unwrap()["event_type"].clone();
    assert_eq!((ids(&app, &run["workflow_id"], &run["run_id"], "ChildCancellationResolved").await[0].clone(),
        resolved[0]["payload"]["child_terminal_event_type"].clone()), (receipt["resolution_history_event_id"].clone(), terminal));
}

/// A child under `abandon` keeps running; its receipt is ready at once.
#[tokio::test]
async fn an_abandoned_child_is_left_running() {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let run = start(&app, "scope-abandoned-child").await;
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let (status, body) = complete(&app, &first, json!([child(&scope, "abandon"), cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let step = requested(&history);
    let resume = claim(&app, "scope-worker", "test").await;
    let at = boundary(&scope, &step["request_id"], 2, "child");
    assert_eq!(task_call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await.0, StatusCode::OK);
    let (status, delivered) = task_call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert_eq!((delivered["child_cancellations"][0]["ready"].clone(), delivered["child_cancellations"][0]["request_id"].clone()),
        (json!(true), Value::Null));
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events_of(&history, "ChildCancellationRequested")[0]["payload"]["request_outcome"], "abandoned");
    let child_run = events_of(&history, "ChildWorkflowScheduled")[0]["payload"].clone();
    let child_history = run_history(&app, &child_run["child_workflow_instance_id"], &child_run["child_workflow_run_id"]).await;
    assert!(events_of(&child_history, "CooperativeCancellationRequested").is_empty());
}

/// .github#1002: a child keeps the request that reached it first, the scope's
/// or an operator's, and the scope's delivery goes on. So it does if the
/// child has ended by then.
#[tokio::test]
async fn a_scope_is_cancelled_while_its_child_is_already_being_cancelled() {
    for case in ["scope only", "operator first", "scope first", "operator first, then the child ends"] {
        let database = TestDatabase::new().await;
        let app = scoped_app(&database).await;
        register_scope_workers(&app).await;
        let run = start(&app, "scope-cancelled-child").await;
        let first = claim(&app, "scope-worker", "test").await;
        let scope = open_scope(&app, &first, 1, "root").await;
        let (status, body) = complete(&app, &first, json!([child(&scope, "try_cancel"), timer(&scope), cancel(&scope)])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let step = requested(&history);
        let child_run = events_of(&history, "ChildRunStarted")[0]["payload"].clone();
        // The child waits for a signal, so that it has something to clean up.
        let child_task = claim(&app, "child-worker", "kids").await;
        let (status, body) = complete(&app, &child_task, json!([{"type": "open_signal_wait", "signal_name": "go"}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let operator = async || {
            let (status, body) = request(&app, "POST", &format!("/api/workflows/{}/cancel", child_run["child_workflow_instance_id"].as_str().unwrap()),
                json!({"reason": "operator", "cleanup_timeout_seconds": 600})).await;
            assert!(matches!(status, StatusCode::ACCEPTED | StatusCode::OK), "{case}: {body}");
            body
        };
        let mut kept = Value::Null;
        if case.starts_with("operator") {
            kept = operator().await["cancellation_request"]["request_id"].clone();
        }

        let resume = claim(&app, "scope-worker", "test").await;
        let at = boundary(&scope, &step["request_id"], 3, "timer");
        let (status, prepared) = task_call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
        assert_eq!(status, StatusCode::OK, "{case}: {prepared}");
        let ended = case.ends_with("ends");
        if ended {
            let cleanup = claim(&app, "child-worker", "kids").await;
            let (status, body) = super::cooperative_children::deliver(&app, &cleanup, &json!({"request_id": kept}), 1, "signal").await;
            assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{case}: {body}");
            let (status, body) = complete(&app, &cleanup, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
        }
        let (status, delivered) = task_call(&app, &resume, "cancellation-scopes/deliver", at).await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{case}: {delivered}");

        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let receipt = &events_of(&history, "ChildCancellationRequested")[0]["payload"];
        assert_eq!(receipt["request_outcome"], if ended { "already_terminal" } else { "accepted" }, "{case}: {receipt}");
        assert_eq!(events_of(&history, "ChildCancellationResolved").len(), usize::from(ended), "{case}: {history}");
        if case == "scope first" {
            let answer = operator().await;
            assert_eq!((&answer["duplicate"], &answer["cancellation_request"]["request_id"]), (&json!(true), &receipt["child_request_id"]), "{answer}");
        }
        let child_history = run_history(&app, &child_run["child_workflow_instance_id"], &child_run["child_workflow_run_id"]).await;
        let requests = events_of(&child_history, "CooperativeCancellationRequested");
        assert_eq!(requests.len(), 1, "{case}: the child is asked once: {child_history}");
        if !kept.is_null() {
            assert_eq!(requests[0]["payload"]["workflow_command_id"], kept, "{case}: the child keeps the operator's request");
        }
        if !ended {
            assert_eq!(receipt["child_request_id"], requests[0]["payload"]["workflow_command_id"], "{case}: {receipt}");
        }
    }
}

/// Server #1808: a scoped activity under `abandon` is left running, as the
/// engine's `ScopedActivityCancellation::fence` leaves it. Its receipt says
/// `abandoned` with no history event, delivery does not wait for it, and its
/// later result is recorded as an ordinary outcome.
#[tokio::test]
async fn an_abandoned_scoped_activity_is_left_running() {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let run = start(&app, "scope-abandoned-activity").await;
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let mut abandoned = activity(&scope);
    abandoned["cancellation_policy"] = json!("abandon");
    abandoned["schedule_to_close_timeout"] = json!(600);
    let (status, body) = complete(&app, &first, json!([abandoned, timer(&scope), cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let leased = activity_poll(&app).await;
    assert!(leased.is_object(), "the abandoned activity is runnable");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let step = requested(&history);
    let execution = events_of(&history, "ActivityScheduled")[0]["payload"]["activity_execution_id"].clone();

    let resume = claim(&app, "scope-worker", "test").await;
    let at = boundary(&scope, &step["request_id"], 2, "activity");
    let (status, prepared) = task_call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let members = &events_of(&history, "CancellationScopeDeliveryPrepared")[0]["payload"]["activity_members"];
    assert_eq!((members[0]["activity_execution_id"].clone(), members[0]["sequence"].clone()), (execution.clone(), json!(2)), "{members}");

    let (status, delivered) = task_call(&app, &resume, "cancellation-scopes/deliver", at.clone()).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert_eq!(delivered["activity_cancellations"], json!([{"fenced": false, "abandoned": true, "waiting_for_stop": false,
        "history_event_id": null, "sequence": 2, "activity_execution_id": execution}]), "{delivered}");
    assert_eq!(delivered["timer_cancellations"][0]["fenced"], true, "{delivered}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(events_of(&history, "ActivityCancelled").is_empty(), "{history}");

    // A repeated delivery answers the same receipt and writes nothing.
    let count = history.as_array().unwrap().len();
    let (status, again) = task_call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &again["history_event_id"]), (StatusCode::OK, &delivered["history_event_id"]), "{again}");
    assert_eq!(again["activity_cancellations"], delivered["activity_cancellations"]);
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await.as_array().unwrap().len(), count);

    // The activity is not asked to stop, and its result is recorded.
    let (status, beat) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/heartbeat", leased["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id": leased["activity_attempt_id"], "lease_owner": leased["lease_owner"]}), PROTOCOL).await;
    assert_eq!((status, &beat["cancel_requested"]), (StatusCode::OK, &json!(false)), "{beat}");
    let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", leased["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id": leased["activity_attempt_id"], "lease_owner": leased["lease_owner"],
            "result": envelope(Payload::String("done".into()))}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "the abandoned activity completes: {body}");

    // The parent continues at the next authored sequence.
    let (status, body) = complete(&app, &resume, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!((events_of(&history, "ActivityCompleted").len(), events_of(&history, "WorkflowCompleted").len()), (1, 1), "{history}");
}

/// An activity leased for provisional delivery and not yet admitted is
/// fenced with no attempt: its admit and release are refused afterwards and
/// it never starts.
#[tokio::test]
async fn a_provisionally_delivered_activity_is_fenced_before_it_starts() {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    let (status, worker) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "scope-worker",
        "task_queue": "test", "runtime": "rust", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
        "capabilities": ["cooperative_cancellation", "activity_delivery_release_v1"]}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{worker}");
    let run = start(&app, "scope-provisional").await;
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let (status, body) = complete(&app, &first, json!([activity(&scope), cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, polled) = request_protocol(&app, "POST", "/api/worker/activity-tasks/poll", json!({"worker_id": "scope-worker",
        "task_queue": "test", "timeout_seconds": 0, "registration_token": worker["registration_token"]}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let leased = polled["task"].clone();
    assert_eq!(leased["admission_required"], true, "{polled}");

    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let step = requested(&history);
    let resume = claim(&app, "scope-worker", "test").await;
    let at = boundary(&scope, &step["request_id"], 2, "activity");
    assert_eq!(task_call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await.0, StatusCode::OK);
    let (status, delivered) = task_call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert_eq!(delivered["activity_cancellations"][0]["fenced"], true, "{delivered}");

    let fence = json!({"lease_owner": leased["lease_owner"], "activity_attempt_id": leased["activity_attempt_id"],
        "registration_token": worker["registration_token"]});
    for route in ["admit", "release"] {
        let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/{route}",
            leased["task_id"].as_str().unwrap()), fence.clone(), PROTOCOL).await;
        assert!(status.is_client_error(), "{route}: {status} {body}");
    }
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let cancelled = events_of(&history, "ActivityCancelled");
    assert_eq!(cancelled.len(), 1, "{history}");
    assert!(cancelled[0]["payload"]["activity_attempt_id"].is_null(), "{history}");
    assert!(events_of(&history, "ActivityStarted").is_empty(), "{history}");
}

/// Server #1807: a run cancellation whose only open waits are inside a
/// shielded scope cannot be delivered there, so the worker acknowledges the
/// request's workflow task as waiting, as the published PHP Server accepted
/// it. Nothing reaches the shielded members and no task loops on the request;
/// each member's resolution wakes the run, and the request is delivered at
/// the first wait outside the scope.
#[tokio::test]
async fn run_cancellation_waits_out_a_shielded_scope_when_its_activity_resolves_first() {
    run_cancellation_waits_out_a_shielded_scope(Member::Activity).await;
}

/// The same when the scope's timer fires first.
#[tokio::test]
async fn run_cancellation_waits_out_a_shielded_scope_when_its_timer_fires_first() {
    run_cancellation_waits_out_a_shielded_scope(Member::Timer).await;
}

#[derive(Clone, Copy, PartialEq)]
enum Member {
    Activity,
    Timer,
}

async fn run_cancellation_waits_out_a_shielded_scope(first: Member) {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let workflow = if first == Member::Activity { "shielded-activity-first" } else { "shielded-timer-first" };
    let run = start(&app, workflow).await;
    let initial = claim(&app, "scope-worker", "test").await;
    let (status, opened) = task_call(&app, &initial, "cancellation-scopes/open",
        json!({"sequence": 1, "parent_scope_id": "root", "shield_parent": true})).await;
    assert_eq!((status, &opened["opened"], &opened["shield_parent"]), (StatusCode::OK, &json!(true), &json!(true)), "{opened}");
    let scope = opened["scope_id"].as_str().unwrap().to_owned();
    // The member that resolves second stays open long enough to be second.
    let delay = if first == Member::Timer { 1 } else { 3 };
    let (status, body) = complete(&app, &initial, json!([activity(&scope),
        {"type": "start_timer", "delay_seconds": delay, "cancellation_scope_id": scope}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let scheduled = std::time::Instant::now();

    let (status, accepted) = request(&app, "POST", &format!("/api/workflows/{workflow}/cancel"),
        json!({"reason": "shutting down", "cleanup_timeout_seconds": 300})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let request_id = accepted["cancellation_request"]["request_id"].clone();
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(events_of(&history, "CancellationScopeRequested").is_empty(), "a shielded scope takes no request: {history}");

    // The request's task: the worker's only open waits are shielded.
    let resume = claim(&app, "scope-worker", "test").await;
    assert_eq!(resume["cancellation_request"]["request_id"], request_id, "{resume}");
    acknowledge_waiting(&app, &database, &run, &resume).await;

    // Nothing reached the shielded members: the activity still runs.
    let leased = activity_poll(&app).await;
    assert!(leased.is_object(), "the shielded activity is still runnable");
    let complete_activity = || async {
        let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", leased["task_id"].as_str().unwrap()),
            json!({"activity_attempt_id": leased["activity_attempt_id"], "lease_owner": leased["lease_owner"],
                "result": envelope(Payload::String("done".into()))}), PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "the shielded activity completes: {body}");
    };
    let fire_timer = || async {
        tokio::time::sleep(std::time::Duration::from_millis(delay * 1000 + 500).saturating_sub(scheduled.elapsed())).await;
    };

    // The first member's resolution wakes the run, still undelivered. The
    // scope waits on its other member, so the worker waits again.
    if first == Member::Activity { complete_activity().await } else { fire_timer().await }
    let woken = claim_soon(&app).await;
    assert!(woken.is_object(), "the first shielded member wakes the run");
    assert_eq!((woken["cancellation_request"]["request_id"].clone(), woken["cancellation_request"]["delivered_at"].clone()),
        (request_id.clone(), Value::Null), "{woken}");
    acknowledge_waiting(&app, &database, &run, &woken).await;

    // The second member's resolution closes the scope, and the request is
    // delivered at the next wait outside it.
    if first == Member::Activity { fire_timer().await } else { complete_activity().await }
    let outside = claim_soon(&app).await;
    assert!(outside.is_object(), "the second shielded member wakes the run");
    assert_eq!(outside["cancellation_request"]["request_id"], request_id, "{outside}");
    let (status, delivered) = task_call(&app, &outside, "deliver-cancellation",
        json!({"request_id": request_id, "sequence": 4, "call_kind": "timer"})).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let (status, body) = complete(&app, &outside, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("cancelled")), "{body}");

    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let order: Vec<_> = history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap()).filter(|kind| matches!(*kind,
        "ActivityCompleted" | "ActivityCancelled" | "TimerFired" | "TimerCancelled" | "CooperativeCancellationDelivered" | "WorkflowCancelled")).collect();
    let members = if first == Member::Activity { ["ActivityCompleted", "TimerFired"] } else { ["TimerFired", "ActivityCompleted"] };
    assert_eq!(order, [members[0], members[1], "CooperativeCancellationDelivered", "WorkflowCancelled"], "{history}");
    assert_eq!(events_of(&history, "CooperativeCancellationDelivered")[0]["payload"]["sequence"], 4, "{history}");
}

/// The waiting acknowledgement is accepted under the pending request, keeps
/// the request undelivered and leaves no workflow task open: the request
/// does not wake the run again while the shielded member is still open.
async fn acknowledge_waiting(app: &Router, database: &TestDatabase, run: &Value, task: &Value) {
    let (status, body) = task_call(app, task, "fail",
        json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting inside a shielded scope"}})).await;
    assert_eq!((status, &body["outcome"], &body["next_task_id"]), (StatusCode::OK, &json!("waiting_for_history"), &Value::Null), "{body}");
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    for kind in ["CooperativeCancellationDelivered", "ActivityCancelled", "TimerCancelled"] {
        assert!(events_of(&history, kind).is_empty(), "{kind}: {history}");
    }
    let sql = format!("SELECT id, status FROM workflow_tasks WHERE workflow_run_id='{}' AND task_type='workflow' AND status IN ('ready','leased')",
        run["run_id"].as_str().unwrap());
    let open = text_rows(database, &sql, &sql, &sql).await;
    assert!(open.is_empty(), "the acknowledgement leaves no workflow task open: {open:?}");
    assert!(claim(app, "scope-worker", "test").await.is_null(), "the pending request does not loop");
    let (status, described) = request(app, "GET", &format!("/api/workflows/{}/runs/{}", run["workflow_id"].as_str().unwrap(),
        run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    assert_eq!(described["status"], "waiting", "{described}");
}

pub(super) async fn activity_poll(app: &Router) -> Value {
    let (status, body) = request_protocol(app, "POST", "/api/worker/activity-tasks/poll",
        json!({"worker_id": "scope-worker", "task_queue": "test", "timeout_seconds": 0}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// Server #1946: a scoped `wait_cancellation_completed` activity holds its
/// scope's delivery until its worker acknowledges the stop. When the
/// delivering task has ended before that acknowledgement, the
/// acknowledgement wakes the run with one workflow task, as a run request's
/// held delivery wakes (Server #958), and the worker delivers again.
#[tokio::test]
async fn a_late_stop_acknowledgement_wakes_the_held_scope_delivery() {
    held_scope_delivery(Stop::AfterClaim).await;
}

/// An acknowledgement while the delivering claim is still leased wakes
/// nothing: that claim delivers again itself.
#[tokio::test]
async fn a_stop_acknowledgement_within_the_delivering_claim_adds_no_task() {
    held_scope_delivery(Stop::WithinClaim).await;
}

/// Server #1990: an acknowledgement that arrives after the delivering claim
/// asked, while it is still leased, wakes the run when that claim then ends
/// waiting for history: the claim never saw the acknowledgement.
#[tokio::test]
async fn a_stop_acknowledgement_before_the_claim_waits_for_history_wakes_the_held_scope_delivery() {
    held_scope_delivery(Stop::WithinClaimThenWaiting).await;
}

#[derive(Clone, Copy, PartialEq)]
enum Stop {
    AfterClaim,
    WithinClaim,
    WithinClaimThenWaiting,
}

async fn held_scope_delivery(stop: Stop) {
    let late = stop != Stop::WithinClaim;
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let workflow = match stop {
        Stop::AfterClaim => "scope-late-stop",
        Stop::WithinClaim => "scope-claimed-stop",
        Stop::WithinClaimThenWaiting => "scope-stop-before-waiting",
    };
    let run = start(&app, workflow).await;
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let mut waited = activity(&scope);
    waited["cancellation_policy"] = json!("wait_cancellation_completed");
    waited["start_to_close_timeout"] = json!(300);
    let (status, body) = complete(&app, &first, json!([waited, {"type": "open_signal_wait", "signal_name": "stop"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let leased = activity_poll(&app).await;
    assert!(leased.is_object(), "the activity starts before its scope is cancelled");

    // A signal handler requests the scope's cancellation.
    let (status, body) = request(&app, "POST", &format!("/api/workflows/{workflow}/signal/stop"), json!([])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let signalled = claim(&app, "scope-worker", "test").await;
    let (status, body) = complete(&app, &signalled, json!([cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let request_id = requested(&history)["request_id"].clone();

    // The delivery is held for the stop.
    let delivering = claim(&app, "scope-worker", "test").await;
    let at = boundary(&scope, &request_id, 2, "activity");
    assert_eq!(task_call(&app, &delivering, "cancellation-scopes/prepare", at.clone()).await.0, StatusCode::OK);
    let (status, held) = task_call(&app, &delivering, "cancellation-scopes/deliver", at.clone()).await;
    assert_eq!((status, &held["delivered"], &held["reason"]),
        (StatusCode::OK, &json!(false), &json!("cancellation_scope_activity_stop_not_acknowledged")), "{held}");
    let path = format!("/api/worker/activity-tasks/{}/acknowledge-cancellation", leased["task_id"].as_str().unwrap());
    let acknowledge = || request_protocol(&app, "POST", &path,
        json!({"activity_attempt_id": leased["activity_attempt_id"], "lease_owner": leased["lease_owner"], "request_id": request_id}), PROTOCOL);
    let delivering = if stop == Stop::WithinClaimThenWaiting {
        // The stop arrives after the claim asked, and the claim then ends.
        let (status, acknowledged) = acknowledge().await;
        assert_eq!((status, &acknowledged["acknowledged"]), (StatusCode::OK, &json!(true)), "{acknowledged}");
        assert!(claim(&app, "scope-worker", "test").await.is_null(), "the leased claim holds the run");
        let (status, body) = task_call(&app, &delivering, "fail",
            json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting for the activity to stop"}})).await;
        assert_eq!((status, &body["outcome"]), (StatusCode::OK, &json!("waiting_for_history")), "{body}");
        let woken = claim(&app, "scope-worker", "test").await;
        assert!(woken.is_object(), "the stop acknowledgement wakes the run once the claim ends");
        assert_eq!((&woken["resume_source_kind"], &woken["workflow_command_id"]),
            (&json!("activity_cancellation_acknowledged"), &request_id), "{woken}");
        assert_eq!(body["next_task_id"], woken["task_id"], "{body}");
        woken
    } else if late {
        // The worker ends its claim before the stop arrives.
        let (status, body) = task_call(&app, &delivering, "fail",
            json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting for the activity to stop"}})).await;
        assert_eq!((status, &body["outcome"]), (StatusCode::OK, &json!("waiting_for_history")), "{body}");
        assert!(claim(&app, "scope-worker", "test").await.is_null(), "nothing wakes the run before the stop");
        let (status, acknowledged) = acknowledge().await;
        assert_eq!((status, &acknowledged["acknowledged"], &acknowledged["duplicate"]), (StatusCode::OK, &json!(true), &json!(false)), "{acknowledged}");
        let (status, repeated) = acknowledge().await;
        assert_eq!((status, &repeated["duplicate"]), (StatusCode::OK, &json!(true)), "{repeated}");
        let woken = claim(&app, "scope-worker", "test").await;
        assert!(woken.is_object(), "the stop acknowledgement wakes the run");
        assert_eq!((&woken["resume_source_kind"], &woken["workflow_command_id"]),
            (&json!("activity_cancellation_acknowledged"), &request_id), "{woken}");
        woken
    } else {
        let (status, acknowledged) = acknowledge().await;
        assert_eq!((status, &acknowledged["acknowledged"]), (StatusCode::OK, &json!(true)), "{acknowledged}");
        delivering
    };
    assert!(claim(&app, "scope-worker", "test").await.is_null(), "no other workflow task");
    let (status, delivered) = task_call(&app, &delivering, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let (status, body) = complete(&app, &delivering, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{body}");
    let run_id = run["run_id"].as_str().unwrap();
    let resumes = text_rows(&database,
        &format!("SELECT id, payload FROM workflow_tasks WHERE workflow_run_id='{run_id}'"),
        &format!("SELECT id::text, payload::text FROM workflow_tasks WHERE workflow_run_id='{run_id}'"),
        &format!("SELECT CAST(id AS CHAR), CAST(payload AS CHAR) FROM workflow_tasks WHERE workflow_run_id='{run_id}'")).await
        .into_iter().filter(|(_, payload)| payload.contains("activity_cancellation_acknowledged")).count();
    assert_eq!(resumes, usize::from(late));
}

/// A scoped `wait_cancellation_completed` activity, started, and its scope's
/// delivery prepared and held for the stop on the delivering claim.
pub(super) struct Held {
    pub(super) run: Value,
    pub(super) leased: Value,
    pub(super) request_id: Value,
    pub(super) delivering: Value,
    pub(super) at: Value,
}

pub(super) async fn hold(app: &Router, workflow: &str, cleanup_timeout_seconds: i64) -> Held {
    let run = start(app, workflow).await;
    let first = claim(app, "scope-worker", "test").await;
    let scope = open_scope(app, &first, 1, "root").await;
    let mut waited = activity(&scope);
    waited["cancellation_policy"] = json!("wait_cancellation_completed");
    waited["start_to_close_timeout"] = json!(300);
    let (status, body) = complete(app, &first, json!([waited, {"type": "open_signal_wait", "signal_name": "stop"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let leased = activity_poll(app).await;
    assert!(leased.is_object(), "the activity starts before its scope is cancelled");
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/signal/stop"), json!([])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let signalled = claim(app, "scope-worker", "test").await;
    let mut cancelled = cancel(&scope);
    cancelled["cleanup_timeout_seconds"] = json!(cleanup_timeout_seconds);
    let (status, body) = complete(app, &signalled, json!([cancelled])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    let request_id = requested(&history)["request_id"].clone();
    let delivering = claim(app, "scope-worker", "test").await;
    let at = boundary(&scope, &request_id, 2, "activity");
    let (status, prepared) = task_call(app, &delivering, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    let (status, held) = task_call(app, &delivering, "cancellation-scopes/deliver", at.clone()).await;
    assert_eq!((status, &held["delivered"], &held["reason"]),
        (StatusCode::OK, &json!(false), &json!("cancellation_scope_activity_stop_not_acknowledged")), "{held}");
    Held { run, leased, request_id, delivering, at }
}

/// Server #2165: a scope is cancelled while its activity waits for the next
/// attempt. Nothing runs that could report a stop, so the delivery doesn't
/// wait for one, whatever ended the last attempt and whether or not history
/// still holds it.
#[tokio::test]
async fn a_scope_is_cancelled_between_two_attempts() {
    for (attempts, timed_out) in [(1, false), (1, true), (12, false), (12, true)] {
        let database = TestDatabase::new().await;
        let app = scoped_app(&database).await;
        register_scope_workers(&app).await;
        start(&app, "between").await;
        let first = claim(&app, "scope-worker", "test").await;
        let scope = open_scope(&app, &first, 1, "root").await;
        let mut waited = activity(&scope);
        waited["cancellation_policy"] = json!("wait_cancellation_completed");
        waited["start_to_close_timeout"] = json!(300);
        waited["retry_policy"] = json!({"max_attempts": 100, "backoff_seconds": [60]});
        let (status, body) = complete(&app, &first, json!([waited, {"type": "open_signal_wait", "signal_name": "stop"}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for attempt in 1..=attempts {
            database.execute("UPDATE workflow_tasks SET available_at='2020-01-02 03:04:05.000000' WHERE task_type='activity' AND status='ready'").await;
            let leased = activity_poll(&app).await;
            assert_eq!(leased["attempt_number"], attempt, "{leased}");
            if timed_out && attempt == attempts {
                activity_cancellation_ack::time_out_attempt(&database).await;
            } else {
                let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/fail", leased["task_id"].as_str().unwrap()),
                    json!({"activity_attempt_id": leased["activity_attempt_id"], "lease_owner": leased["lease_owner"],
                        "failure": {"message": "refused", "type": "ConnectionError"}}), PROTOCOL).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
        }
        let (status, body) = request(&app, "POST", "/api/workflows/between/signal/stop", json!([])).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let signalled = claim(&app, "scope-worker", "test").await;
        let (status, body) = complete(&app, &signalled, json!([cancel(&scope)])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let delivering = claim(&app, "scope-worker", "test").await;
        let history = run_history(&app, &delivering["workflow_id"], &delivering["run_id"]).await;
        let at = boundary(&scope, &requested(&history)["request_id"], 2, "activity");
        assert_eq!(task_call(&app, &delivering, "cancellation-scopes/prepare", at.clone()).await.0, StatusCode::OK);
        let (status, delivered) = task_call(&app, &delivering, "cancellation-scopes/deliver", at).await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{attempts} attempts, timed out: {timed_out}: {delivered}");
        database.execute("UPDATE workflow_tasks SET available_at='2020-01-02 03:04:05.000000' WHERE task_type='activity' AND status='ready'").await;
        assert!(activity_poll(&app).await.is_null(), "a cancelled activity isn't tried again");
        let history = run_history(&app, &delivering["workflow_id"], &delivering["run_id"]).await;
        let cancelled = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "ActivityCancelled").count();
        assert_eq!(cancelled, 1, "{history}");
    }
}

/// The delivering claim ends waiting for history.
async fn wait_for_history(app: &Router, task: &Value) -> Value {
    let (status, body) = task_call(app, task, "fail",
        json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting for the activity to stop"}})).await;
    assert_eq!((status, &body["outcome"]), (StatusCode::OK, &json!("waiting_for_history")), "{body}");
    body
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Outcome {
    Complete,
    Fail,
}

/// The activity's own result, after a request cancelled the attempt.
pub(super) async fn report(app: &Router, leased: &Value, outcome: Outcome) -> (StatusCode, Value) {
    let (route, extra) = match outcome {
        Outcome::Complete => ("complete", json!({"result": envelope(Payload::String("done".into()))})),
        Outcome::Fail => ("fail", json!({"failure": {"message": "gave up", "type": "explore.stopped", "non_retryable": true}})),
    };
    let mut body = json!({"activity_attempt_id": leased["activity_attempt_id"], "lease_owner": leased["lease_owner"]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    request_protocol(app, "POST", &format!("/api/worker/activity-tasks/{}/{route}", leased["task_id"].as_str().unwrap()), body, PROTOCOL).await
}

/// The run's workflow tasks whose payload names `kind` as the resume source.
async fn resumes(database: &TestDatabase, run: &Value, kind: &str) -> usize {
    let run_id = run["run_id"].as_str().unwrap();
    text_rows(database,
        &format!("SELECT id, payload FROM workflow_tasks WHERE workflow_run_id='{run_id}'"),
        &format!("SELECT id::text, payload::text FROM workflow_tasks WHERE workflow_run_id='{run_id}'"),
        &format!("SELECT CAST(id AS CHAR), CAST(payload AS CHAR) FROM workflow_tasks WHERE workflow_run_id='{run_id}'")).await
        .into_iter().filter(|(_, payload)| payload.contains(&format!("\"{kind}\""))).count()
}

/// Server #1991: a `wait_cancellation_completed` activity that finishes before
/// it observes its scope's cancellation reports a result, not an
/// acknowledgement. The result is refused as stale, and it is also the stop:
/// it records the acknowledgement (`evidence_source: activity_result`) once
/// and wakes the held delivery.
#[tokio::test]
async fn a_stale_completion_is_the_stop_of_a_held_scope_activity() {
    stale_result_stop(Outcome::Complete, false).await;
}

#[tokio::test]
async fn a_stale_failure_is_the_stop_of_a_held_scope_activity() {
    stale_result_stop(Outcome::Fail, false).await;
}

/// The interleaving explorer's ordering: the result arrives while the
/// delivering claim is still leased, and the claim then waits for history.
#[tokio::test]
async fn a_stale_completion_during_the_delivering_claim_wakes_the_held_scope_delivery() {
    stale_result_stop(Outcome::Complete, true).await;
}

async fn stale_result_stop(outcome: Outcome, within_claim: bool) {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let workflow = match (outcome, within_claim) {
        (Outcome::Complete, false) => "scope-stale-complete",
        (Outcome::Fail, false) => "scope-stale-fail",
        (_, true) => "scope-stale-in-claim",
    };
    let held = hold(&app, workflow, 300).await;
    if !within_claim {
        wait_for_history(&app, &held.delivering).await;
        assert!(claim(&app, "scope-worker", "test").await.is_null(), "nothing wakes the run before the stop");
    }
    let (status, refused) = report(&app, &held.leased, outcome).await;
    assert_eq!((status, &refused["reason"], &refused["recorded"]), (StatusCode::CONFLICT, &json!("stale_attempt"), &json!(false)), "{refused}");
    if outcome == Outcome::Complete {
        assert_eq!(refused["activity_status"], "cancelled", "{refused}");
    }
    let history = run_history(&app, &held.run["workflow_id"], &held.run["run_id"]).await;
    let receipts = events_of(&history, "ActivityCancellationAcknowledged");
    assert_eq!(receipts.len(), 1, "{history}");
    let receipt = receipts[0].clone();
    assert_eq!((&receipt["payload"]["evidence_source"], &receipt["payload"]["callback_state"], &receipt["payload"]["request_id"],
        &receipt["payload"]["activity_attempt_id"], &receipt["payload"]["lease_owner"], &receipt["payload"]["received_after_deadline"]),
        (&json!("activity_result"), &json!("stopped"), &held.request_id, &held.leased["activity_attempt_id"],
            &held.leased["lease_owner"], &json!(false)), "{receipt}");
    for kind in ["ActivityCompleted", "ActivityFailed"] {
        assert!(events_of(&history, kind).is_empty(), "the result itself is not recorded: {history}");
    }

    // A repeated result and a later acknowledgement find the receipt.
    let (status, repeated) = report(&app, &held.leased, outcome).await;
    assert_eq!((status, &repeated["reason"]), (StatusCode::CONFLICT, &json!("stale_attempt")), "{repeated}");
    let (status, acknowledged) = request_protocol(&app, "POST",
        &format!("/api/worker/activity-tasks/{}/acknowledge-cancellation", held.leased["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id": held.leased["activity_attempt_id"], "lease_owner": held.leased["lease_owner"],
            "request_id": held.request_id}), PROTOCOL).await;
    assert_eq!((status, &acknowledged["acknowledged"], &acknowledged["duplicate"]), (StatusCode::OK, &json!(true), &json!(true)), "{acknowledged}");
    let receipt_id = ids(&app, &held.run["workflow_id"], &held.run["run_id"], "ActivityCancellationAcknowledged").await;
    assert_eq!((receipt_id.len(), &acknowledged["history_event_id"]), (1, &receipt_id[0]), "{acknowledged}");
    let (status, observed) = request_protocol(&app, "POST",
        &format!("/api/worker/activity-tasks/{}/status", held.leased["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id": held.leased["activity_attempt_id"], "lease_owner": held.leased["lease_owner"]}), PROTOCOL).await;
    assert_eq!((status, &observed["cancellation_acknowledgement"]["callback_state"]), (StatusCode::OK, &json!("stopped")), "{observed}");

    let woken = if within_claim {
        assert!(claim(&app, "scope-worker", "test").await.is_null(), "the leased claim holds the run");
        let ended = wait_for_history(&app, &held.delivering).await;
        let woken = claim(&app, "scope-worker", "test").await;
        assert_eq!(ended["next_task_id"], woken["task_id"], "{ended}");
        woken
    } else {
        claim(&app, "scope-worker", "test").await
    };
    assert!(woken.is_object(), "the result wakes the held delivery");
    assert_eq!((&woken["resume_source_kind"], &woken["workflow_command_id"]),
        (&json!("activity_cancellation_acknowledged"), &held.request_id), "{woken}");
    assert!(claim(&app, "scope-worker", "test").await.is_null(), "one workflow task");
    let (status, delivered) = task_call(&app, &woken, "cancellation-scopes/deliver", held.at.clone()).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let (status, body) = complete(&app, &woken, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{body}");
    assert_eq!(resumes(&database, &held.run, "activity_cancellation_acknowledged").await, 1);
}

/// Server #1991, #2054: a held delivery whose activity never answers, as when
/// its worker has crashed, waits only until the scope's cleanup time is over,
/// and nothing else would wake the run then. The maintenance pass records the
/// stop with the reason `wait_limit` (Server #2095) and leaves exactly one
/// workflow task, however many passes run, and the worker delivers. A result
/// that arrives later records nothing.
#[tokio::test]
async fn a_held_scope_delivery_wakes_once_when_its_cleanup_time_is_over() {
    const PASS: &str = "/api/system/repair/pass";
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let prepared_at = chrono::Utc::now();
    let held = hold(&app, "scope-cleanup-ends", 2).await;
    wait_for_history(&app, &held.delivering).await;
    let (status, early) = request(&app, "POST", PASS, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{early}");
    if chrono::Utc::now() < prepared_at + chrono::Duration::seconds(2) {
        assert!(claim(&app, "scope-worker", "test").await.is_null(), "nothing wakes the run before its cleanup time is over");
    }
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;

    // Concurrent passes leave one task between them.
    let ((first_status, first), (second_status, second)) = tokio::join!(request(&app, "POST", PASS, json!({})), request(&app, "POST", PASS, json!({})));
    assert_eq!((first_status, second_status), (StatusCode::OK, StatusCode::OK), "{first} {second}");
    assert_eq!(first["deadline_expired_tasks_created"].as_i64().unwrap() + second["deadline_expired_tasks_created"].as_i64().unwrap()
        + early["deadline_expired_tasks_created"].as_i64().unwrap(), 1, "{early} {first} {second}");
    let woken = claim(&app, "scope-worker", "test").await;
    assert!(woken.is_object(), "the end of the cleanup time wakes the run");
    assert_eq!((&woken["resume_source_kind"], &woken["workflow_command_id"]),
        (&json!("activity_cancellation_acknowledged"), &held.request_id), "{woken}");
    assert!(claim(&app, "scope-worker", "test").await.is_null(), "one workflow task");
    let (status, delivered) = task_call(&app, &woken, "cancellation-scopes/deliver", held.at.clone()).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let (status, body) = complete(&app, &woken, json!([timer("root")])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Later passes and a late result add no task.
    let (status, again) = request(&app, "POST", PASS, json!({})).await;
    assert_eq!((status, &again["deadline_expired_tasks_created"], &again["repaired_missing_tasks"]), (StatusCode::OK, &json!(0), &json!(0)), "{again}");
    let (status, late) = report(&app, &held.leased, Outcome::Complete).await;
    assert_eq!((status, &late["reason"]), (StatusCode::CONFLICT, &json!("stale_attempt")), "{late}");
    let history = run_history(&app, &held.run["workflow_id"], &held.run["run_id"]).await;
    let receipts = events_of(&history, "ActivityCancellationAcknowledged");
    assert_eq!((receipts.len(), &receipts[0]["payload"]["received_after_deadline"], &receipts[0]["payload"]["evidence_source"]),
        (1, &json!(true), &json!("wait_limit")), "{history}");
    assert!(claim(&app, "scope-worker", "test").await.is_null(), "the late result adds no task");
    assert_eq!(resumes(&database, &held.run, "activity_cancellation_acknowledged").await, 1);
}

/// Server #2063: an update's task doesn't deliver the scope's cancellation,
/// so the stop that arrives while one is open still wakes the held delivery.
#[tokio::test]
async fn a_stop_wakes_a_held_scope_delivery_while_an_update_waits() {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "scope-worker", "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
        "capabilities": ["cooperative_cancellation", "workflow_updates"],
        "workflow_command_contracts": {"echo": {"signals": ["stop"], "signal_contracts": [{"name": "stop", "parameters": []}],
            "updates": ["set"], "update_validators": [], "update_contracts": [{"name": "set", "parameters": []}]}}}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let held = hold(&app, "scope-stop-beside-update", 300).await;
    wait_for_history(&app, &held.delivering).await;
    let (status, update) = request(&app, "POST", "/api/workflows/scope-stop-beside-update/update/set",
        json!({"input": envelope(Payload::Array(vec![])), "wait_for": "accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    let (status, refused) = report(&app, &held.leased, Outcome::Complete).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    let mut woken = claim(&app, "scope-worker", "test").await;
    if applied_update(&woken).is_string() {
        let (status, body) = complete(&app, &woken, json!([{"type": "complete_update", "update_id": update["update_id"],
            "result": envelope(Payload::Null)}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        woken = claim(&app, "scope-worker", "test").await;
    }
    assert_eq!(woken["resume_source_kind"], "activity_cancellation_acknowledged", "{woken}");
    let (status, delivered) = task_call(&app, &woken, "cancellation-scopes/deliver", held.at.clone()).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
}

/// A delivery that waits for a child keeps the number of a step that isn't
/// recorded yet. The answer to an update takes no number, so it's accepted
/// meanwhile. A step isn't. The update arrives before the delivery is prepared,
/// and the same task answers it, or afterwards.
#[tokio::test]
async fn an_update_is_answered_while_a_scope_delivery_waits_for_a_child() {
    for early in [true, false] {
        answers_beside_a_waiting_delivery(early).await;
    }
}

async fn answers_beside_a_waiting_delivery(early: bool) {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "scope-worker", "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
        "capabilities": ["cooperative_cancellation", "workflow_updates"],
        "workflow_command_contracts": {"echo": {"signals": [], "updates": ["set"], "update_validators": [],
            "update_contracts": [{"name": "set", "parameters": []}]}}}), PROTOCOL).await;
    assert!(status.is_success(), "{body}");
    let run = start(&app, "scope-update-beside-child").await;
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let (status, body) = complete(&app, &first, json!([child(&scope, "wait_cancellation_completed"), cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let at = boundary(&scope, &requested(&history)["request_id"], 4, "timer");
    let update = async || {
        let (status, update) = request(&app, "POST", "/api/workflows/scope-update-beside-child/update/set",
            json!({"input": envelope(Payload::Array(vec![])), "wait_for": "accepted"})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{update}");
        update["update_id"].clone()
    };
    let mut update_id = if early { update().await } else { Value::Null };
    let mut task = claim(&app, "scope-worker", "test").await;
    let (status, prepared) = task_call(&app, &task, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let (status, held) = task_call(&app, &task, "cancellation-scopes/deliver", at.clone()).await;
    assert_eq!((status, &held["reason"]), (StatusCode::CONFLICT, &json!("cancellation_scope_child_completion_not_established")), "{held}");
    if !early {
        wait_for_history(&app, &task).await;
        update_id = update().await;
        task = claim(&app, "scope-worker", "test").await;
    }
    assert_eq!(applied_update(&task), update_id, "{task}");
    let answer = json!({"type": "complete_update", "update_id": update_id, "result": envelope(Payload::Null)});
    let (status, refused) = complete(&app, &task, json!([answer, timer("root")])).await;
    assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("operation_cancellation_delivery_reserved")), "{refused}");
    let (status, body) = complete(&app, &task, json!([answer])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(claim(&app, "scope-worker", "test").await.is_null(), "the delivery still waits for the child");

    let child_task = claim(&app, "child-worker", "kids").await;
    let (status, body) = complete(&app, &child_task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let woken = claim_soon(&app).await;
    let (status, delivered) = task_call(&app, &woken, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let (status, body) = complete(&app, &woken, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events_of(&history, "UpdateCompleted").len(), 1, "{history}");
}

/// The handler of an update cancels another scope while a delivery waits for a
/// child or for an activity. The Server can't record that before the delivery,
/// so the worker gives its task back, and the update stays open. The task that
/// delivers answers it, also one of another worker (Server #2306). The step
/// ends after the task is back, or before, or never. A task that answers another
/// update goes back with that answer.
#[tokio::test]
async fn a_task_goes_back_beside_a_waiting_delivery_and_an_open_update() {
    for step in ["child", "activity"] {
        for end in ["after", "before", "never"] {
            for answers_another in [true, false] {
                gives_back_beside_a_waiting_delivery(step, end, answers_another).await;
            }
        }
    }
}

async fn gives_back_beside_a_waiting_delivery(step: &str, end: &str, answers_another: bool) {
    let case = format!("{step}, ends {end}, answers another update: {answers_another}");
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    for worker in ["scope-worker", "next-worker"] {
        let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": worker, "task_queue": "test",
            "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
            "capabilities": ["cooperative_cancellation", "workflow_updates"],
            "workflow_command_contracts": {"echo": {"signals": [], "updates": ["set"], "update_validators": [],
                "update_contracts": [{"name": "set", "parameters": []}]}}}), PROTOCOL).await;
        assert!(status.is_success(), "{body}");
    }
    let run = start(&app, "gives-back").await;
    let first = claim(&app, "scope-worker", "test").await;
    let (scope, other) = (open_scope(&app, &first, 1, "root").await, open_scope(&app, &first, 2, "root").await);
    let mut waited = if step == "child" { child(&scope, "wait_cancellation_completed") } else { activity(&scope) };
    waited["cancellation_policy"] = json!("wait_cancellation_completed");
    let mut cancels = cancel(&scope);
    cancels["cleanup_timeout_seconds"] = json!(if end == "never" { 2 } else { 300 });
    let (status, body) = complete(&app, &first, json!([waited])).await;
    assert_eq!(status, StatusCode::OK, "{case}: {body}");
    let leased = if step == "child" { claim(&app, "child-worker", "kids").await } else { activity_poll(&app).await };
    assert!(leased.is_object(), "{case}");
    let update = async || {
        let (status, update) = request(&app, "POST", "/api/workflows/gives-back/update/set",
            json!({"input": envelope(Payload::Array(vec![])), "wait_for": "accepted"})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{update}");
        update["update_id"].clone()
    };
    let answer = |update: &Value| json!({"type": "complete_update", "update_id": update, "result": envelope(Payload::Null)});
    let asks = |update: &Value| json!({"type": "request_scope_cancellation", "scope_id": other, "reason": "enough", "update_id": update});
    let waits = async |task: &Value|
        task_call(&app, task, "fail", json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting"}})).await;

    // The first update's handler cancels the scope with the step.
    let opening = update().await;
    let task = claim(&app, "scope-worker", "test").await;
    let (status, body) = complete(&app, &task, json!([cancels, answer(&opening)])).await;
    assert_eq!(status, StatusCode::OK, "{case}: {body}");
    let (second, third) = (update().await, update().await);
    let give_back = async |task: &Value| if answers_another { complete(&app, task, json!([answer(&third)])).await } else { waits(task).await };
    let task = claim(&app, "scope-worker", "test").await;
    let (status, refused) = give_back(&task).await;
    assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("update_not_answered")), "{case}: nothing is prepared: {refused}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let at = boundary(&scope, &requested(&history)["request_id"], 5, "timer");
    let (status, prepared) = task_call(&app, &task, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{case}: {prepared}");
    let (_, held) = task_call(&app, &task, "cancellation-scopes/deliver", at.clone()).await;
    assert_eq!(held["delivered"], json!(false), "{case}: {held}");
    let (status, refused) = complete(&app, &task, json!([asks(&second), answer(&second)])).await;
    assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("operation_cancellation_delivery_reserved")), "{case}: {refused}");
    let (status, refused) = complete(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("update_not_answered")), "{case}: {refused}");

    let ends = async || if step == "child" {
        complete(&app, &leased, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await
    } else {
        report(&app, &leased, Outcome::Complete).await
    };
    if end == "before" {
        ends().await;
    }
    let (status, body) = give_back(&task).await;
    assert_eq!(status, StatusCode::OK, "{case}: {body}");
    if end == "after" {
        assert!(claim(&app, "scope-worker", "test").await.is_null(), "{case}: the run waits for the step");
        // That needs no repair.
        let (status, report) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
        assert_eq!((status, &report["selected_missing_task_candidates"]), (StatusCode::OK, &json!(0)), "{case}: {report}");
        let (_, debug) = request(&app, "GET", "/api/workflows/gives-back/debug", Value::Null).await;
        assert_eq!(debug["execution"]["liveness_state"], if step == "child" { "waiting_for_child" } else { "waiting_for_cancellation" }, "{case}: {debug}");
        assert!(claim(&app, "scope-worker", "test").await.is_null(), "{case}: the run still waits");
        ends().await;
    }
    if end == "never" {
        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
        let (status, body) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
    }
    let mut woken = Value::Null;
    for _ in 0..50 {
        woken = claim(&app, "next-worker", "test").await;
        if woken.is_object() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(woken.is_object(), "{case}: the run goes on");
    let (status, delivered) = task_call(&app, &woken, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{case}: {delivered}");
    let (status, refused) = waits(&woken).await;
    assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("update_not_answered")), "{case}: after the delivery: {refused}");
    let mut answers = vec![asks(&second), answer(&second)];
    if !answers_another {
        answers.push(answer(&third));
    }
    let (status, body) = complete(&app, &woken, json!(answers)).await;
    assert_eq!(status, StatusCode::OK, "{case}: {body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!((events_of(&history, "UpdateApplied").len(), events_of(&history, "UpdateCompleted").len()), (3, 3), "{case}: {history}");
}

/// A timed-out activity is finished, whenever its deadline came, so its scope
/// can still be cancelled (Server #2084).
#[tokio::test]
async fn a_scope_is_cancelled_after_its_activity_timed_out() {
    for (case, options) in [
        ("during its attempt", json!({"start_to_close_timeout": 1, "retry_policy": {"max_attempts": 1}})),
        ("before its first attempt", json!({"schedule_to_close_timeout": 1})),
        ("between two attempts", json!({"schedule_to_close_timeout": 3, "retry_policy": {"max_attempts": 3, "backoff_seconds": [1]}})),
    ] {
        let database = TestDatabase::new().await;
        let app = scoped_app(&database).await;
        register_scope_workers(&app).await;
        let run = start(&app, "scope-after-timeout").await;
        let first = claim(&app, "scope-worker", "test").await;
        let scope = open_scope(&app, &first, 1, "root").await;
        let mut command = activity(&scope);
        command.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        let (status, body) = complete(&app, &first, json!([command])).await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        if case != "before its first attempt" {
            let leased = activity_poll(&app).await;
            assert!(leased["task_id"].is_string(), "{case}: {leased}");
            if case == "between two attempts" {
                let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/fail", leased["task_id"].as_str().unwrap()),
                    json!({"lease_owner": leased["lease_owner"], "activity_attempt_id": leased["activity_attempt_id"],
                        "failure": {"type": "RuntimeException", "message": "try again", "non_retryable": false}}), PROTOCOL).await;
                assert_eq!(status, StatusCode::OK, "{case}: {body}");
            }
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        let caught = loop {
            let task = claim(&app, "scope-worker", "test").await;
            if !task.is_null() {
                break task;
            }
            assert!(tokio::time::Instant::now() < deadline, "{case}: the timeout never woke the run");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(events_of(&history, "ActivityTimedOut").len(), 1, "{case}: {history}");
        let (status, body) = complete(&app, &caught, json!([timer(&scope), cancel(&scope)])).await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        let request = requested(&run_history(&app, &run["workflow_id"], &run["run_id"]).await)["request_id"].clone();
        let resume = claim(&app, "scope-worker", "test").await;
        let at = boundary(&scope, &request, 3, "timer");
        let (status, prepared) = task_call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
        assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{case}: {prepared}");
        let (status, delivered) = task_call(&app, &resume, "cancellation-scopes/deliver", at.clone()).await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{case}: {delivered}");
        let receipt = &delivered["activity_cancellations"][0];
        assert_eq!((&receipt["fenced"], &receipt["history_event_id"]), (&json!(false), &Value::Null), "{case}: {delivered}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert!(events_of(&history, "ActivityCancelled").is_empty(), "{case}: {history}");
        let (status, again) = task_call(&app, &resume, "cancellation-scopes/deliver", at).await;
        assert_eq!((status, &again["activity_cancellations"]), (StatusCode::OK, &delivered["activity_cancellations"]), "{case}: {again}");
    }
}

/// Server #2195: a workflow that waits inside a scope gets the run's
/// cancellation there, so what it does then is its cleanup. A scope that the
/// workflow cancelled itself says nothing about the run's cancellation.
#[tokio::test]
async fn a_cancellation_delivered_in_a_scope_starts_the_cleanup() {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let error = json!({"type": "fail_workflow", "exception_type": "CardError", "message": "declined"});
    let mut marked = error.clone();
    marked["failure"] = json!({"interruption": "cancellation"});
    for (workflow, own, end, outcome, closed_as) in [
        ("scope-failed", false, &error, "failed", "cleanup_failed"),
        ("scope-completed", false, &marked, "completed", "cancelled"),
        ("scope-own", true, &error, "", "failed"),
    ] {
        let run = start(&app, workflow).await;
        let path = format!("/api/workflows/{workflow}/runs/{}", run["run_id"].as_str().unwrap());
        let first = claim(&app, "scope-worker", "test").await;
        let scope = open_scope(&app, &first, 1, "root").await;
        let commands = if own { json!([timer(&scope), cancel(&scope)]) } else { json!([timer(&scope)]) };
        let (status, body) = complete(&app, &first, commands).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if !own {
            let (status, body) = request(&app, "POST", &format!("{path}/cancel"), json!({"reason": "Sold out"})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        }
        let task = claim(&app, "scope-worker", "test").await;
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let at = boundary(&scope, &events_of(&history, "CancellationScopeRequested")[0]["payload"]["request_id"], 2, "timer");
        for route in ["prepare", "deliver"] {
            let (status, body) = task_call(&app, &task, &format!("cancellation-scopes/{route}"), at.clone()).await;
            assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
        }
        if own {
            let (status, body) = request(&app, "POST", &format!("{path}/cancel"), json!({"reason": "Sold out"})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        }
        let (status, body) = complete(&app, &task, json!([end])).await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        if own {
            // The workflow was never given the run's cancellation, so its own end counts (Server #2233).
            let failed = &events_of(&history, "WorkflowFailed")[0]["payload"];
            assert_eq!((&failed["message"], &failed["cancellation_too_late"]["reason"]), (&json!("declined"), &json!("Sold out")), "{failed}");
            assert_eq!(body["run_status"], closed_as, "{body}");
            continue;
        }
        let closed = &events_of(&history, "WorkflowCancelled")[0]["payload"];
        let cleanup = &closed["cancellation_cleanup"];
        assert_eq!((&closed["closed_reason"], &cleanup["outcome"]), (&json!(closed_as), &json!(outcome)), "{workflow}: {closed}");
        assert_eq!(cleanup["failure"], if outcome == "failed" { json!({"type": "CardError", "message": "declined"}) } else { Value::Null }, "{closed}");
        let delivered = ids(&app, &run["workflow_id"], &run["run_id"], "CancellationScopeDelivered").await[0].clone();
        assert_eq!((&cleanup["delivery_history_event_id"], &cleanup["delivery_sequence"]),
            (&delivered, &json!(2)), "{workflow}: {closed}");
        // The debug view accepts that outcome and shows the same delivery.
        let (status, debug) = request(&app, "GET", &format!("{path}/debug"), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{debug}");
        let node = &debug["cancellation_cascade"]["runs"][0];
        assert_eq!((&node["cleanup"]["outcome"], &node["delivery"]["history_event_id"]),
            (&json!(outcome), &cleanup["delivery_history_event_id"]), "{debug}");
    }
}

// Server #2100: a workflow cancels a scope a second time and then opens
// another one. No checkpoint takes the request, so the worker completes its
// task with it and opens the scope in the next one.
#[tokio::test]
async fn a_repeated_scope_request_leaves_the_workflow_its_next_turn() {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let run = start(&app, "scope-twice").await;
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let (status, body) = complete(&app, &first, json!([timer(&scope), cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = claim(&app, "scope-worker", "test").await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let request_id = events_of(&history, "CancellationScopeRequested")[0]["payload"]["request_id"].clone();
    let at = boundary(&scope, &request_id, 2, "timer");
    for route in ["cancellation-scopes/prepare", "cancellation-scopes/deliver"] {
        let (status, body) = task_call(&app, &second, route, at.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = complete(&app, &second, json!([cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created_task_ids"].as_array().map(Vec::len), Some(1), "{body}");
    let third = claim(&app, "scope-worker", "test").await;
    open_scope(&app, &third, 5, "root").await;
    let (status, body) = complete(&app, &third, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{body}");
}

/// A scope's cancellation that has reached all its members holds the run no
/// longer: a run that then waits for nothing is repaired like any other,
/// before the cleanup deadline and after it.
#[tokio::test]
async fn a_delivered_scope_does_not_keep_an_idle_run_from_its_repair() {
    const PASS: &str = "/api/system/repair/pass";
    let mut seen = Vec::new();
    for late in [false, true] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        runtime.set_maintenance_repair(false);
        let app = router(runtime.clone());
        register_scope_workers(&app).await;
        let run = start(&app, "scope-is-over").await;
        let first = claim(&app, "scope-worker", "test").await;
        let scope = open_scope(&app, &first, 1, "root").await;
        let (status, body) = complete(&app, &first, json!([timer(&scope), cancel(&scope)])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let second = claim(&app, "scope-worker", "test").await;
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let at = boundary(&scope, &requested(&history)["request_id"], 2, "timer");
        for route in ["cancellation-scopes/prepare", "cancellation-scopes/deliver"] {
            let (status, body) = task_call(&app, &second, route, at.clone()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        // This leaves nothing that could wake the run.
        let (status, body) = complete(&app, &second, json!([{"type": "record_side_effect", "result": envelope(Payload::Long(1))}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if late {
            database.execute("UPDATE workflow_runs SET cancellation_scope_recovery_until='2020-01-02 03:04:05.000000' WHERE cancellation_scope_recovery_until IS NOT NULL").await;
        }
        let mut passes = Vec::new();
        for _ in 0..3 {
            let (status, report) = request(&app, "POST", PASS, json!({})).await;
            assert_eq!(status, StatusCode::OK, "{report}");
            passes.push(report["repaired_missing_tasks"].as_i64().unwrap());
        }
        let path = format!("/api/workflows/scope-is-over/runs/{}/observation", run["run_id"].as_str().unwrap());
        let (_, state) = request(&app, "GET", &path, Value::Null).await;
        let turn = claim(&app, "scope-worker", "test").await.is_object();
        seen.push((late, passes, state["liveness_state"].clone(), state["liveness_reason"].clone(), turn));
        runtime.close().await;
        database.remove().await;
    }
    assert!(seen.iter().all(|(.., turn)| *turn), "{seen:#?}");
}

/// A signal that arrived before the scope's wait for it: the cancellation ends
/// the wait, no open wait is left behind, and the next wait takes the signal.
#[tokio::test]
async fn a_cancelled_wait_whose_signal_was_there_before_it_is_over() {
    let mut seen = Vec::new();
    for again in [false, true] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        runtime.set_maintenance_repair(false);
        let app = router(runtime.clone());
        register_scope_workers(&app).await;
        let run = start(&app, "early").await;
        let first = claim(&app, "scope-worker", "test").await;
        let (status, body) = request(&app, "POST", "/api/workflows/early/signal/go", json!([])).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let scope = open_scope(&app, &first, 1, "root").await;
        let wait = json!({"type": "open_signal_wait", "signal_name": "go", "cancellation_scope_id": scope});
        let (status, body) = complete(&app, &first, json!([cancel(&scope), wait])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let second = claim(&app, "scope-worker", "test").await;
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let at = boundary(&scope, &requested(&history)["request_id"], 3, "signal");
        for route in ["cancellation-scopes/prepare", "cancellation-scopes/deliver"] {
            let (status, body) = task_call(&app, &second, route, at.clone()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let next = if again { json!({"type": "open_signal_wait", "signal_name": "go"}) } else { json!({"type": "record_side_effect", "result": envelope(Payload::Long(1))}) };
        let (status, body) = complete(&app, &second, json!([next])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let path = format!("/api/workflows/early/runs/{}/observation", run["run_id"].as_str().unwrap());
        let (_, state) = request(&app, "GET", &path, Value::Null).await;
        let turn = claim(&app, "scope-worker", "test").await;
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let kinds = history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap().to_owned()).collect::<Vec<_>>().join(" ");
        seen.push((again, state["liveness_state"].clone(), state["liveness_reason"].clone(), turn.is_object(), kinds));
        runtime.close().await;
        database.remove().await;
    }
    // With the wait over, nothing is open, and the run gets its next task at
    // once (Server #2225).
    assert_eq!((&seen[0].1, seen[0].3), (&json!("workflow_task_ready"), true), "the cancelled wait is over: {seen:#?}");
    assert!(seen[1].3 && seen[1].4.contains("SignalWaitOpened SignalApplied"), "the next wait takes the signal: {seen:#?}");
}

/// sdk-rust#764: a cancelled scope stops all its open steps, whatever the
/// worker's code had around them. Only a shielded scope of its own keeps a
/// step running.
#[tokio::test]
async fn a_cancelled_scope_leaves_only_the_steps_of_a_shielded_scope_inside() {
    let database = TestDatabase::new().await;
    let app = scoped_app(&database).await;
    register_scope_workers(&app).await;
    let run = start(&app, "scope-with-shielded-scope").await;
    let first = claim(&app, "scope-worker", "test").await;
    let outer = open_scope(&app, &first, 1, "root").await;
    let (status, opened) = task_call(&app, &first, "cancellation-scopes/open",
        json!({"sequence": 2, "parent_scope_id": outer, "shield_parent": true})).await;
    assert_eq!((status, &opened["opened"]), (StatusCode::OK, &json!(true)), "{opened}");
    let shielded = opened["scope_id"].as_str().unwrap().to_owned();
    let short = json!({"type": "start_timer", "delay_seconds": 1, "cancellation_scope_id": shielded});
    let (status, body) = complete(&app, &first, json!([timer(&outer), short, timer(&outer), cancel(&outer)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let request = requested(&history)["request_id"].clone();
    let resume = claim(&app, "scope-worker", "test").await;
    let at = boundary(&outer, &request, 3, "timer");
    let (status, body) = task_call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = task_call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    acknowledge(&app, &resume).await;
    let fired = claim_soon(&app).await;
    assert!(fired.is_object(), "the step in the shielded scope wakes the run");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let sequences = |kind: &str| events_of(&history, kind).iter().map(|event| event["payload"]["sequence"].as_i64().unwrap()).collect::<Vec<_>>();
    assert_eq!((sequences("TimerCancelled"), sequences("TimerFired")), (vec![3, 5], vec![4]), "{history}");
}

async fn acknowledge(app: &Router, task: &Value) {
    let (status, body) = task_call(app, task, "fail",
        json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting for the shielded scope"}})).await;
    assert_eq!((status, &body["outcome"]), (StatusCode::OK, &json!("waiting_for_history")), "{body}");
}
