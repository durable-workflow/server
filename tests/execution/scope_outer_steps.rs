use super::scope_execution::*;
use super::*;

// A workflow starts a step, opens a scope and waits in it for that step. The
// scope's cancellation reaches the workflow there, and the step goes on.

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Activity,
    Child,
    Timer,
}

impl Step {
    fn command(self, scope: &str) -> Value {
        let mut command = match self {
            Step::Activity => activity(scope),
            Step::Child => child(scope, "abandon"),
            Step::Timer => timer(scope),
        };
        if scope == "root" {
            command.as_object_mut().unwrap().remove("cancellation_scope_id");
        }
        command
    }

    /// The step's end, and the kind of its event.
    async fn end(self, database: &TestDatabase, app: &Router) -> &'static str {
        match self {
            Step::Activity => {
                let leased = activity_poll(app).await;
                let (status, body) = report(app, &leased, Outcome::Complete).await;
                assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{body}");
                "ActivityCompleted"
            }
            Step::Child => {
                let task = claim(app, "child-worker", "kids").await;
                let (status, body) = complete(app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(7))}])).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                "ChildRunCompleted"
            }
            Step::Timer => {
                database.execute("UPDATE workflow_run_timers SET fire_at='2020-01-01 00:00:00' WHERE status='pending'").await;
                database.execute("UPDATE workflow_tasks SET available_at='2020-01-01 00:00:00' WHERE task_type='timer' AND status='ready'").await;
                "TimerFired"
            }
        }
    }
}

/// Waits for a step that has the sequence `step`, at the next sequence `at`.
fn handle(scope: &str, request: &Value, at: i64, step: i64) -> Value {
    json!({"scope_id": scope, "request_id": request, "sequence": at, "call_kind": "selection_handle",
        "operation_sequence": step, "operation_sequence_span": 1})
}

fn request_of(history: &Value, scope: &str) -> Value {
    let request = events_of(history, "CancellationScopeRequested").into_iter().find(|event| event["payload"]["scope_id"] == scope);
    request.unwrap_or_else(|| panic!("{history}"))["payload"]["request_id"].clone()
}

async fn deliver(app: &Router, task: &Value, at: &Value) -> Value {
    for (route, done) in [("cancellation-scopes/prepare", "prepared"), ("cancellation-scopes/deliver", "delivered")] {
        let (status, body) = task_call(app, task, route, at.clone()).await;
        assert_eq!((status, &body[done]), (StatusCode::OK, &json!(true)), "{at} {body}");
        if done == "delivered" {
            return body;
        }
    }
    unreachable!()
}

/// Waits for the end of the step with sequence 2.
async fn wait_for(app: &Router, run: &Value, kind: &str) {
    for _ in 0..100 {
        let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
        if events_of(&history, kind).iter().any(|event| event["payload"]["sequence"] == 2) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("no {kind}");
}

async fn goes_back(app: &Router, task: &Value) {
    let (status, body) = task_call(app, task, "fail",
        json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting for the step"}})).await;
    assert_eq!((status, &body["outcome"]), (StatusCode::OK, &json!("waiting_for_history")), "{body}");
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ends {
    BeforeTheRequest,
    BeforeThePreparation,
    BeforeTheDelivery,
    AfterTheDelivery,
}

/// The step belongs to the run, to the scope around the cancelled one, or to a
/// scope that the workflow has left. It ends at each moment around the delivery.
#[tokio::test]
async fn a_scope_is_cancelled_where_it_waits_for_a_step_of_another_scope() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_scope_workers(&app).await;
    for step in [Step::Activity, Step::Child, Step::Timer] {
        for owner in ["the run", "the scope around it", "a scope beside it"] {
            for ends in [Ends::BeforeTheRequest, Ends::BeforeThePreparation, Ends::BeforeTheDelivery, Ends::AfterTheDelivery] {
                reaches_the_workflow(&database, &app, step, owner, ends).await;
            }
        }
    }
}

async fn reaches_the_workflow(database: &TestDatabase, app: &Router, step: Step, owner: &str, ends: Ends) {
    let case = format!("{step:?}, {owner}, {ends:?}");
    let run = start(app, &format!("outer-step-{step:?}-{}-{ends:?}", owner.len())).await;
    // Sequence 1: a scope. 2: the step. 3: the scope that gets the cancellation. 4: its request.
    let first = claim(app, "scope-worker", "test").await;
    let other = open_scope(app, &first, 1, "root").await;
    let (status, body) = complete(app, &first, json!([step.command(if owner == "the run" { "root" } else { &other }), {"type": "start_timer", "delay_seconds": 0}])).await;
    assert_eq!(status, StatusCode::OK, "{case}: {body}");
    let second = claim_soon(app).await;
    let scope = open_scope(app, &second, 4, if owner == "the scope around it" { &other } else { "root" }).await;
    if ends == Ends::BeforeTheRequest {
        wait_for(app, &run, step.end(database, app).await).await;
    }
    let (status, body) = complete(app, &second, json!([cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{case}: {body}");
    let request = request_of(&run_history(app, &run["workflow_id"], &run["run_id"]).await, &scope);
    // The request wakes the workflow.
    let resume = claim_soon(app).await;
    assert!(resume.is_object(), "{case}");
    let at = handle(&scope, &request, 6, 2);
    if ends == Ends::BeforeTheRequest {
        // Then the workflow has the step's result there.
        let (status, body) = task_call(app, &resume, "cancellation-scopes/prepare", at).await;
        assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("cancellation_delivery_not_eligible")), "{case}: {body}");
        return;
    }
    if ends == Ends::BeforeThePreparation {
        wait_for(app, &run, step.end(database, app).await).await;
    }
    let (status, prepared) = task_call(app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{case}: {prepared}");
    if ends == Ends::BeforeTheDelivery {
        wait_for(app, &run, step.end(database, app).await).await;
    }
    let delivered = deliver(app, &resume, &at).await;
    for members in ["activity_cancellations", "timer_cancellations", "child_cancellations", "wait_cancellations"] {
        assert!(delivered[members].as_array().is_none_or(Vec::is_empty), "{case}: {delivered}");
    }

    // The workflow leaves the scope and waits for the step again, until it ends.
    let ended = if ends == Ends::AfterTheDelivery {
        goes_back(app, &resume).await;
        let kind = step.end(database, app).await;
        wait_for(app, &run, kind).await;
        let woken = claim_soon(app).await;
        assert!(woken.is_object(), "{case}: the step's end wakes the workflow");
        assert_eq!(events_of(&woken["history_events"], kind).iter().filter(|event| event["payload"]["sequence"] == 2).count(), 1, "{case}: {woken}");
        woken
    } else {
        resume
    };
    let (status, body) = complete(app, &ended, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{case}: {body}");
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    for kind in ["ActivityCancelled", "TimerCancelled", "ChildCancellationRequested"] {
        assert!(events_of(&history, kind).is_empty(), "{case}: {history}");
    }
}

/// The workflow waits for a step of the run in a scope inside another one. Both
/// scopes are cancelled from outside, the inner one first, and then the run.
/// Each cancellation wakes the workflow and reaches it at that step.
#[tokio::test]
async fn each_scope_around_and_then_the_run_is_cancelled_at_the_same_step() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let run = start(&app, "outer-step-twice").await;
    for (worker, queue) in [("scope-worker", "test"), ("child-worker", "kids")] {
        let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": worker, "task_queue": queue,
            "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
            "capabilities": ["cooperative_cancellation", "workflow_updates"], "workflow_command_contracts": {"echo": {
                "signals": [], "signal_contracts": [], "updates": ["stop"], "update_validators": [],
                "update_contracts": [{"name": "stop", "parameters": []}]}}}), PROTOCOL).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    // Sequence 1: the step. 2: the outer scope. 3: the inner one.
    let first = claim(&app, "scope-worker", "test").await;
    let (status, body) = complete(&app, &first, json!([activity("root"), {"type": "start_timer", "delay_seconds": 0}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = claim_soon(&app).await;
    let outer = open_scope(&app, &second, 3, "root").await;
    let inner = open_scope(&app, &second, 4, &outer).await;
    goes_back(&app, &second).await;

    // Each request takes a sequence, and so does each delivery.
    for (scope, at) in [(&inner, 6), (&outer, 8)] {
        let (status, update) = request(&app, "POST", "/api/workflows/outer-step-twice/update/stop",
            json!({"input": envelope(Payload::Array(vec![])), "wait_for": "accepted"})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{update}");
        let updating = claim(&app, "scope-worker", "test").await;
        let (status, body) = complete(&app, &updating, json!([cancel(scope),
            {"type": "complete_update", "update_id": update["update_id"], "result": envelope(Payload::Null)}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let resume = claim(&app, "scope-worker", "test").await;
        assert_eq!(resume["resume_source_kind"], "cancellation_scope_request", "{resume}");
        let request = request_of(&resume["history_events"], scope);
        deliver(&app, &resume, &handle(scope, &request, at, 1)).await;
        goes_back(&app, &resume).await;
    }

    let (status, body) = request(&app, "POST", "/api/workflows/outer-step-twice/cancel", json!({"cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let resume = claim(&app, "scope-worker", "test").await;
    let (status, body) = task_call(&app, &resume, "deliver-cancellation", json!({"request_id": body["cancellation_request"]["request_id"],
        "sequence": 9, "call_kind": "selection_handle", "operation_sequence": 1, "operation_sequence_span": 1})).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    let (status, body) = complete(&app, &resume, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("cancelled")), "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events_of(&history, "CancellationScopeDelivered").len(), 2, "{history}");
    assert_eq!(events_of(&history, "ActivityCancelled").len(), 1, "only the run's cancellation stops the step: {history}");
}
