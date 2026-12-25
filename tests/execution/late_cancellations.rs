use super::*;
use std::time::Duration;

// Server #2233: what a workflow has done counts. A cancellation that a
// workflow was never given, because it ended by itself first, changes nothing
// about how its run ends. The run says that the cancellation came too late.

const REQUEST: &str = "CooperativeCancellationRequested";

async fn post(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", path, body, "1.20").await
}

async fn workers(app: &Router) {
    for (worker, queue, workflows) in [("test-worker", "test", json!(["echo"])), ("kids-worker", "kids", json!(["child"]))] {
        let (status, body) = post(app, "/api/worker/register", json!({"worker_id": worker, "task_queue": queue, "runtime": "php",
            "supported_workflow_types": workflows, "supported_activity_types": ["act"], "capabilities": ["cooperative_cancellation"]})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
}

/// The next task of a kind, waiting up to ten seconds for it.
async fn next(app: &Router, queue: &str, kind: &str) -> Value {
    for _ in 0..200 {
        let (status, body) = post(app, &format!("/api/worker/{kind}-tasks/poll"),
            json!({"worker_id": format!("{queue}-worker"), "task_queue": queue, "timeout_seconds": 0})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if !body["task"].is_null() {
            return body["task"].clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no {kind} task on {queue}");
}

async fn call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    post(app, &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body).await
}

async fn finish(app: &Router, task: &Value, commands: Value) -> Value {
    let (status, body) = call(app, task, "complete", json!({"commands": commands})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn cancel(app: &Router, workflow: &str) {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/cancel"), json!({"reason": "Ordered twice"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

async fn described(app: &Router, workflow: &str) -> Value {
    request(app, "GET", &format!("/api/workflows/{workflow}"), Value::Null).await.1
}

fn events<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

fn complete() -> Value {
    json!({"type": "complete_workflow", "result": envelope(Payload::String("shipped".into()))})
}

fn fail() -> Value {
    json!({"type": "fail_workflow", "exception_type": "CardError", "message": "declined"})
}

fn activity() -> Value {
    json!({"type": "schedule_activity", "activity_type": "act", "queue": "test", "arguments": envelope(Payload::Array(vec![]))})
}

/// When the cancellation is requested, seen from the workflow's last task.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Moment {
    /// The task waits for a worker, which then gets the request with it.
    Waiting,
    /// A worker has the task.
    Claimed,
    /// The same, and the worker has renewed its lease.
    Renewed,
}

/// The run ended the way the workflow did, and its history, its description
/// and its timeline say that the cancellation came too late.
async fn ended_by_itself(app: &Router, run: &Value, failed: bool) {
    let workflow = run["workflow_id"].as_str().unwrap();
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    let requested = events(&history, REQUEST);
    assert_eq!(requested.len(), 1, "{workflow}: {history}");
    assert!(events(&history, "WorkflowCancelled").is_empty(), "{workflow}: {history}");
    let ends = events(&history, if failed { "WorkflowFailed" } else { "WorkflowCompleted" });
    assert_eq!(ends.len(), 1, "{workflow}: {history}");
    let last = ends[0];
    let late = &last["payload"]["cancellation_too_late"];
    assert_eq!((&late["request_id"], &late["reason"]), (&requested[0]["payload"]["cancellation"]["request_id"], &json!("Ordered twice")), "{workflow}: {last}");
    assert!(late["requested_at"].is_string(), "{workflow}: {last}");
    assert!(last["payload"].get("cancellation_cleanup").is_none(), "{workflow}: {last}");

    let shown = described(app, workflow).await;
    assert_eq!(shown["status"], if failed { "failed" } else { "completed" }, "{shown}");
    assert_eq!(shown["cancellation_too_late"], json!({"requested_at": late["requested_at"], "reason": "Ordered twice"}), "{shown}");
    for absent in ["cleanup_failure", "stop_reason"] {
        assert!(shown.get(absent).is_none(), "{absent}: {shown}");
    }
    if failed {
        assert_eq!(last["payload"]["message"], "declined", "{last}");
    } else {
        assert_eq!(shown["output"], json!("shipped"), "{shown}");
    }

    let path = format!("/api/workflows/{workflow}/runs/{}", run["run_id"].as_str().unwrap());
    let (status, export) = request(app, "GET", &format!("{path}/history/export"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{export}");
    assert!(export.to_string().contains("The cancellation came too late."), "{workflow}: the timeline doesn't say it");
    let (status, debug) = request(app, "GET", &format!("{path}/debug"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{debug}");
    let node = &debug["cancellation_cascade"]["runs"][0];
    assert_eq!((&node["lifecycle"], &node["cleanup"]["outcome"], &node["cleanup"]["request_id"]),
        (&shown["status"], &json!("too_late"), &late["request_id"]), "{debug}");
    assert_eq!(debug["cancellation_cascade"]["inspection_complete"], true, "{debug}");
}

#[tokio::test]
async fn a_workflow_that_ends_before_it_gets_the_cancellation_ends_as_it_did() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for moment in [Moment::Waiting, Moment::Claimed, Moment::Renewed] {
        // The last task is the only one, or follows an activity.
        for after_activity in [false, true] {
            // A run of which no worker has done anything is cancelled at once.
            if moment == Moment::Waiting && !after_activity {
                continue;
            }
            for failed in [false, true] {
                let workflow = format!("{moment:?}-{after_activity}-{failed}").to_lowercase();
                let run = start(&app, &workflow).await;
                if after_activity {
                    finish(&app, &next(&app, "test", "workflow").await, json!([activity()])).await;
                    let leased = next(&app, "test", "activity").await;
                    let (status, body) = post(&app, &format!("/api/worker/activity-tasks/{}/complete", leased["task_id"].as_str().unwrap()),
                        json!({"activity_attempt_id": leased["activity_attempt_id"], "lease_owner": leased["lease_owner"], "result": envelope(Payload::Long(1))})).await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                }
                if moment == Moment::Waiting {
                    cancel(&app, &workflow).await;
                }
                let task = next(&app, "test", "workflow").await;
                assert_eq!((&task["workflow_id"], task["cancellation_request"].is_object()), (&run["workflow_id"], moment == Moment::Waiting), "{task}");
                if moment == Moment::Renewed {
                    let (status, body) = call(&app, &task, "heartbeat", json!({})).await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                }
                if moment != Moment::Waiting {
                    cancel(&app, &workflow).await;
                }
                let answer = finish(&app, &task, json!([if failed { fail() } else { complete() }])).await;
                assert_eq!(answer["run_status"], if failed { "failed" } else { "completed" }, "{workflow}: {answer}");
                ended_by_itself(&app, &run, failed).await;
            }
        }
    }

    // After the end there is nothing to cancel, and nothing says otherwise.
    let run = start(&app, "ended").await;
    finish(&app, &next(&app, "test", "workflow").await, json!([complete()])).await;
    request(&app, "POST", "/api/workflows/ended/cancel", json!({"reason": "Ordered twice"})).await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(events(&history, REQUEST).is_empty(), "{history}");
    let shown = described(&app, "ended").await;
    assert_eq!((&shown["status"], shown.get("cancellation_too_late")), (&json!("completed"), None), "{shown}");
    runtime.close().await;
    database.remove().await;
}

// Once the workflow was given the cancellation, all that follows is its
// cleanup: the run is cancelled, whatever the workflow returns.
#[tokio::test]
async fn a_workflow_that_was_given_the_cancellation_is_cancelled() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for (workflow, end, closed_as) in [("returns", complete(), "cancelled"), ("raises", fail(), "cleanup_failed")] {
        let run = start(&app, workflow).await;
        finish(&app, &next(&app, "test", "workflow").await, json!([{"type": "start_timer", "delay_seconds": 600}])).await;
        cancel(&app, workflow).await;
        let task = next(&app, "test", "workflow").await;
        let (_, delivered) = call(&app, &task, "deliver-cancellation",
            json!({"request_id": task["cancellation_request"]["request_id"], "sequence": 1, "call_kind": "timer"})).await;
        assert_eq!(delivered["delivered"], true, "{delivered}");
        assert_eq!(finish(&app, &task, json!([end])).await["run_status"], "cancelled");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(events(&history, "WorkflowCancelled")[0]["payload"]["closed_reason"], closed_as, "{history}");
        assert!(described(&app, workflow).await.get("cancellation_too_late").is_none());
    }
    runtime.close().await;
    database.remove().await;
}

// The parent cancels its child while the child's last task is with a worker:
// it gets what the child has done.
#[tokio::test]
async fn a_parent_gets_the_result_of_a_child_that_ended_before_its_cancellation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for failed in [false, true] {
        let workflow = format!("parent-{failed}");
        let parent = start(&app, &workflow).await;
        finish(&app, &next(&app, "test", "workflow").await, json!([{"type": "start_child_workflow", "workflow_type": "child", "queue": "kids",
            "arguments": envelope(Payload::Array(vec![])), "cancellation_policy": "wait_cancellation_completed",
            "retry_policy": {"max_attempts": 5, "backoff_seconds": [0]}}])).await;
        let child = next(&app, "kids", "workflow").await;
        cancel(&app, &workflow).await;
        let task = next(&app, "test", "workflow").await;
        let at = json!({"request_id": task["cancellation_request"]["request_id"], "sequence": 1, "call_kind": "child"});
        let (_, held) = call(&app, &task, "deliver-cancellation", at.clone()).await;
        assert_eq!(held["reason"], "cancellation_waiting_for_child", "{held}");

        let answer = finish(&app, &child, json!([if failed { fail() } else { complete() }])).await;
        assert_eq!(answer["run_status"], if failed { "failed" } else { "completed" }, "{answer}");
        let history = run_history(&app, &child["workflow_id"], &child["run_id"]).await;
        assert!(history.as_array().unwrap().last().unwrap()["payload"]["cancellation_too_late"].is_object(), "{history}");

        let history = run_history(&app, &parent["workflow_id"], &parent["run_id"]).await;
        let ended = events(&history, if failed { "ChildRunFailed" } else { "ChildRunCompleted" });
        assert_eq!(ended.len(), 1, "{history}");
        assert_eq!(events(&history, "ChildRunStarted").len(), 1, "it isn't started again: {history}");
        if failed {
            assert_eq!(ended[0]["payload"]["message"], "declined", "{history}");
        } else {
            assert_eq!(ended[0]["payload"]["result"], envelope(Payload::String("shipped".into())), "{history}");
        }

        let task = next(&app, "test", "workflow").await;
        let (_, delivered) = call(&app, &task, "deliver-cancellation", at).await;
        assert_eq!(delivered["delivered"], true, "{delivered}");
        assert_eq!(finish(&app, &task, json!([complete()])).await["run_status"], "cancelled");
    }
    runtime.close().await;
    database.remove().await;
}

// The run's time is over in the same moment. It times out, whatever the
// workflow and the cancellation wanted.
#[tokio::test]
async fn a_run_whose_time_is_over_times_out() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for failed in [false, true] {
        for cancelled in [false, true] {
            let workflow = format!("over-{failed}-{cancelled}");
            let (status, run) = request(&app, "POST", "/api/workflows", json!({"workflow_id": workflow, "workflow_type": "echo", "task_queue": "test",
                "input": envelope(Payload::Array(vec![])), "run_timeout_seconds": 2})).await;
            assert_eq!(status, StatusCode::CREATED, "{run}");
            let task = next(&app, "test", "workflow").await;
            if cancelled {
                cancel(&app, &workflow).await;
            }
            tokio::time::sleep(Duration::from_millis(2100)).await;
            call(&app, &task, "complete", json!({"commands": [if failed { fail() } else { complete() }]})).await;
            let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
            assert_eq!(history.as_array().unwrap().last().unwrap()["event_type"], "WorkflowTimedOut", "{workflow}: {history}");
            assert!(described(&app, &workflow).await.get("cancellation_too_late").is_none());
        }
    }
    runtime.close().await;
    database.remove().await;
}

// A signal that came with the cancellation is given to the workflow first, as
// always. The next task carries both, and the workflow gets the cancellation
// at its next step or ends without one.
#[tokio::test]
async fn a_signal_beside_the_late_cancellation_isnt_lost() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let run = start(&app, "signalled").await;
    let task = next(&app, "test", "workflow").await;
    let (status, body) = request(&app, "POST", "/api/workflows/signalled/signal/note", json!({"input": envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    cancel(&app, "signalled").await;
    let answer = finish(&app, &task, json!([complete()])).await;
    if answer["run_status"] != "completed" {
        let task = next(&app, "test", "workflow").await;
        assert!(task["cancellation_request"].is_object(), "{task}");
        finish(&app, &task, json!([complete()])).await;
    }
    ended_by_itself(&app, &run, false).await;
    runtime.close().await;
    database.remove().await;
}

// A scope cancels its child while the child's last task is with a worker. It
// gets what the child has done, before or after the scope's delivery.
#[tokio::test]
async fn a_scope_gets_the_result_of_a_child_that_ends_in_the_same_moment() {
    use super::scope_execution::{boundary, cancel as cancel_scope, child as child_in, open_scope, requested, timer};
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for failed in [false, true] {
        for first in ["child", "delivery"] {
            let workflow = format!("scoped-{failed}-{first}");
            let parent = start(&app, &workflow).await;
            let task = next(&app, "test", "workflow").await;
            let scope = open_scope(&app, &task, 1, "root").await;
            finish(&app, &task, json!([child_in(&scope, "try_cancel"), timer(&scope), cancel_scope(&scope)])).await;
            let child = next(&app, "kids", "workflow").await;
            let task = next(&app, "test", "workflow").await;
            let step = requested(&run_history(&app, &parent["workflow_id"], &parent["run_id"]).await);
            let at = boundary(&scope, &step["request_id"], 3, "timer");
            let (status, prepared) = call(&app, &task, "cancellation-scopes/prepare", at.clone()).await;
            assert_eq!(status, StatusCode::OK, "{workflow}: {prepared}");
            let ends = async || {
                let answer = finish(&app, &child, json!([if failed { fail() } else { complete() }])).await;
                assert_eq!(answer["run_status"], if failed { "failed" } else { "completed" }, "{workflow}: {answer}");
            };
            if first == "child" {
                ends().await;
            }
            let (status, delivered) = call(&app, &task, "cancellation-scopes/deliver", at).await;
            assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{workflow}: {delivered}");
            if first == "delivery" {
                ends().await;
            }
            let history = run_history(&app, &parent["workflow_id"], &parent["run_id"]).await;
            let ended = events(&history, if failed { "ChildRunFailed" } else { "ChildRunCompleted" });
            assert_eq!(ended.len(), 1, "{workflow}: {history}");
            if failed {
                assert_eq!(ended[0]["payload"]["message"], "declined", "{workflow}: {history}");
            } else {
                assert_eq!(ended[0]["payload"]["result"], envelope(Payload::String("shipped".into())), "{workflow}: {history}");
            }
            assert_eq!(events(&history, "ChildRunStarted").len(), 1, "{workflow}: it isn't started again: {history}");
            // The scope's cancellation was no error of the workflow, so it goes on.
            assert_eq!(finish(&app, &task, json!([complete()])).await["run_status"], "completed", "{workflow}");
        }
    }
    runtime.close().await;
    database.remove().await;
}
