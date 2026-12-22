//! Server #2037: an open parent and its open children, imported from Workflow,
//! finish here. The bundles are unmodified exports of Workflow 2.52.0. Each
//! test runs on the selected execution backend.
use super::workflow_import_fences::{import, with_integrity};
use super::workflow_import_open_runs::{accept, approve, complete, finish_after_updates, moved_to_now, next, pay, refuses, run_activity, ROUTE};
use super::*;

macro_rules! exports {
    ($($name:literal),+ $(,)?) => {
        fn export(name: &str) -> Value {
            moved_to_now(match name {
                $($name => include_str!(concat!("../Fixtures/Execution/embedded-2.52.0/", $name, ".json")),)+
                _ => panic!("no export named {name}"),
            })
        }
    };
}
exports!("child", "child-of-parent", "child-closed", "child-continued", "child-continued.child-2", "child-failed",
    "child-failed.child-1.failed-1",
    "child-policies", "child-policies.child-1", "grandparent", "grandparent.child-1", "grandparent.child-2",
    "parallel-child-half", "parallel-child-half.child-2", "parallel-child-mixed", "parallel-child-mixed.child-1",
    "parallel-children", "parallel-children.child-1", "parallel-children.child-2",
    "updatable-parent", "updatable-parent.child-1", "updatable-parent.child-2");

struct Lab {
    database: TestDatabase,
    runtime: Runtime,
    app: Router,
    token: Value,
}

impl Lab {
    async fn new() -> Self {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let kinds: Vec<String> = ["supervisor", "child-shape", "child-then-wait", "child-failed", "child-policies", "grandparent",
            "parallel-child-half", "parallel-child-mixed", "parallel-parent"].iter().map(|kind| format!("orders.shape.{kind}")).collect();
        let body = json!({"worker_id":"worker","task_queue":"orders","runtime":"php","supported_workflow_types":kinds,
            "supported_activity_types":["orders.reserve-inventory","orders.capture-payment"],
            "capabilities":["activity_delivery_release_v1","cooperative_cancellation"]});
        let (status, reply) = request_protocol(&app, "POST", "/api/worker/register", body, "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{reply}");
        Self { database, runtime, app, token: reply["registration_token"].clone() }
    }

    async fn close(self) {
        drop(self.app);
        self.runtime.close().await;
        self.database.remove().await;
    }

    /// Answers the next workflow task, which must be the document's.
    async fn turn(&self, document: &Value, commands: Value) {
        let task = next(&self.app, "workflow", &self.token).await;
        assert_eq!(task["workflow_id"], document["workflow"]["instance_id"], "{task}");
        let (status, reply) = finish_task(&self.app, &task, commands).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    }

    async fn idle(&self) {
        let task = next(&self.app, "workflow", &self.token).await;
        assert!(task.is_null(), "{task}");
    }

    /// The child's signal arrives and the child closes.
    async fn finish_child(&self, child: &Value) {
        approve(&self.app, child["workflow"]["instance_id"].as_str().unwrap()).await;
        self.turn(child, complete()).await;
        self.closed(child, "completed").await;
    }

    async fn closed(&self, document: &Value, status: &str) {
        let path = format!("/api/workflows/{}", document["workflow"]["instance_id"].as_str().unwrap());
        let (code, run) = request(&self.app, "GET", &path, Value::Null).await;
        assert_eq!((code, &run["status"]), (StatusCode::OK, &json!(status)), "{run}");
    }

    /// The payloads of the run's events of one type.
    async fn events(&self, document: &Value, kind: &str) -> Vec<Value> {
        let events = run_history(&self.app, &document["workflow"]["instance_id"], &document["workflow"]["run_id"]).await;
        events.as_array().unwrap().iter().filter(|event| event["event_type"] == kind)
            .map(|event| event["payload"].clone()).collect()
    }
}

#[tokio::test]
async fn an_imported_parent_gets_the_result_of_its_imported_child() {
    let lab = Lab::new().await;
    let (parent, child) = (export("child"), export("child-of-parent"));
    let report = accept(&lab.app, "child", &child).await;
    let warnings = report["eligibility"]["warnings"].as_array().unwrap();
    assert_eq!((warnings.len(), &warnings[0]["rule"]), (1, &json!("open_run.child_of_parent")), "{report}");
    let message = warnings[0]["message"].as_str().unwrap();
    assert!(message.contains(parent["workflow"]["run_id"].as_str().unwrap()), "{message}");
    accept(&lab.app, "parent", &parent).await;
    lab.idle().await;
    lab.finish_child(&child).await;
    let [result] = lab.events(&parent, "ChildRunCompleted").await.try_into().unwrap();
    assert_eq!(result["child_workflow_run_id"], child["workflow"]["run_id"], "{result}");
    lab.turn(&parent, complete()).await;
    lab.closed(&parent, "completed").await;
    lab.close().await;
}

/// The child closes while an update's task on the parent waits for a worker.
#[tokio::test]
async fn an_update_waiting_for_a_worker_does_not_hold_an_imported_parent() {
    let lab = Lab::new().await;
    // One worker per type, so the update's task can wait while the children run.
    let mut token = Value::Null;
    for (id, kind) in [("kid", "orders.shape.child-shape"), ("worker", "orders.shape.updatable-parent")] {
        let contract = json!({"signals":["approve"],"queries":["isReleased"],"query_contracts":[{"name":"isReleased","parameters":[]}],
            "updates":["release"],"update_contracts":[{"name":"release","parameters":[]}],"update_validators":[]});
        let body = json!({"worker_id":id,"task_queue":"orders","runtime":"php","supported_workflow_types":[kind],"workflow_command_contracts":{kind:contract},
            "capabilities":["workflow_updates","update_validation_tasks","activity_delivery_release_v1"]});
        let (status, reply) = request_protocol(&lab.app, "POST", "/api/worker/register", body, "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{reply}");
        token = reply["registration_token"].clone();
    }
    let [parent, first, second] = ["updatable-parent", "updatable-parent.child-1", "updatable-parent.child-2"].map(export);
    for document in [&first, &second, &parent] {
        accept(&lab.app, "family", document).await;
    }
    for (index, child) in [&first, &second].into_iter().enumerate() {
        if index == 1 {
            let (status, reply) = request(&lab.app, "POST", "/api/workflows/updatable-parent/update/release",
                json!({"input":envelope(Payload::Array(vec![])),"wait_for":"accepted"})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        }
        approve(&lab.app, child["workflow"]["instance_id"].as_str().unwrap()).await;
        let (status, reply) = request_protocol(&lab.app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id":"kid","task_queue":"orders","timeout_seconds":0}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let (status, reply) = finish_task(&lab.app, &reply["task"], complete()).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    }
    finish_after_updates(&lab.app, "updatable-parent", &token).await;
    lab.closed(&parent, "completed").await;
    lab.close().await;
}

#[tokio::test]
async fn an_open_child_is_imported_before_its_parent() {
    let lab = Lab::new().await;
    let (parent, child) = (export("child"), export("child-of-parent"));
    refuses(&lab.app, &parent, "open_run.child_not_imported", child["workflow"]["run_id"].as_str().unwrap()).await;
    let (status, _) = request(&lab.app, "GET", "/api/workflows/child", Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // One of two is not enough, and the message names the other.
    accept(&lab.app, "first", &export("parallel-children.child-1")).await;
    let second = export("parallel-children.child-2");
    refuses(&lab.app, &export("parallel-children"), "open_run.child_not_imported", second["workflow"]["run_id"].as_str().unwrap()).await;
    accept(&lab.app, "second", &second).await;
    accept(&lab.app, "group", &export("parallel-children")).await;
    lab.close().await;
}

#[tokio::test]
async fn a_child_that_closes_before_its_parent_arrives_still_resolves_it() {
    for (how, event, status) in [("complete", "ChildRunCompleted", "completed"), ("fail", "ChildRunFailed", "failed"),
        ("cancel", "ChildRunCancelled", "cancelled"), ("terminate", "ChildRunTerminated", "terminated")] {
        let lab = Lab::new().await;
        let (parent, child) = (export("child"), export("child-of-parent"));
        accept(&lab.app, "child", &child).await;
        let id = child["workflow"]["instance_id"].as_str().unwrap();
        match how {
            "complete" => lab.finish_child(&child).await,
            "fail" => {
                approve(&lab.app, id).await;
                lab.turn(&child, json!([{"type":"fail_workflow","message":"broken here"}])).await;
            }
            _ => {
                let (code, reply) = request(&lab.app, "POST", &format!("/api/workflows/{id}/{how}"), json!({"reason":"stopped here"})).await;
                assert!(code.is_success(), "{reply}");
            }
        }
        lab.closed(&child, status).await;
        accept(&lab.app, "parent", &parent).await;
        let [result] = lab.events(&parent, event).await.try_into().unwrap();
        assert_eq!(result["child_status"], status, "{result}");
        if how == "complete" {
            assert!(!result["output"].is_null(), "{result}");
        } else {
            assert!(result["message"].as_str().unwrap().contains("here"), "{result}");
        }
        lab.turn(&parent, complete()).await;
        lab.closed(&parent, "completed").await;
        lab.close().await;
    }
}

#[tokio::test]
async fn a_child_that_continues_as_new_before_its_parent_arrives_still_resolves_it() {
    let lab = Lab::new().await;
    let (parent, child) = (export("child"), export("child-of-parent"));
    accept(&lab.app, "child", &child).await;
    approve(&lab.app, child["workflow"]["instance_id"].as_str().unwrap()).await;
    let again = json!([{"type":"continue_as_new","workflow_type":"orders.shape.child-shape",
        "arguments":envelope(Payload::Array(vec![]))}]);
    lab.turn(&child, again.clone()).await;
    lab.turn(&child, again.clone()).await;
    accept(&lab.app, "parent", &parent).await;
    let started = lab.events(&parent, "ChildRunStarted").await;
    assert_eq!(started.iter().map(|event| event["child_run_number"].as_i64().unwrap()).collect::<Vec<_>>(), [1, 2, 3], "{started:?}");
    // It continues once more with its parent here, then finishes.
    lab.turn(&child, again).await;
    lab.turn(&child, complete()).await;
    let [result] = lab.events(&parent, "ChildRunCompleted").await.try_into().unwrap();
    assert_eq!(result["child_run_number"], 4, "{result}");
    lab.turn(&parent, complete()).await;
    lab.closed(&parent, "completed").await;
    lab.close().await;
}

#[tokio::test]
async fn an_imported_group_with_children_finishes_once_every_member_has() {
    let lab = Lab::new().await;
    // Two children.
    let children = [export("parallel-children.child-1"), export("parallel-children.child-2")];
    for child in &children {
        accept(&lab.app, "child", child).await;
    }
    // The first closes before the parent arrives, the second after.
    lab.finish_child(&children[0]).await;
    let parent = export("parallel-children");
    accept(&lab.app, "parent", &parent).await;
    lab.idle().await;
    lab.finish_child(&children[1]).await;
    lab.turn(&parent, complete()).await;
    lab.closed(&parent, "completed").await;
    // A member that had closed in the source application isn't needed here.
    let (parent, child) = (export("parallel-child-half"), export("parallel-child-half.child-2"));
    accept(&lab.app, "child", &child).await;
    accept(&lab.app, "parent", &parent).await;
    lab.idle().await;
    lab.finish_child(&child).await;
    lab.turn(&parent, complete()).await;
    lab.closed(&parent, "completed").await;
    // A child beside an activity.
    let (parent, child) = (export("parallel-child-mixed"), export("parallel-child-mixed.child-1"));
    accept(&lab.app, "child", &child).await;
    accept(&lab.app, "parent", &parent).await;
    lab.finish_child(&child).await;
    lab.idle().await;
    let activity = next(&lab.app, "activity", &lab.token).await;
    run_activity(&lab.app, "mixed", &activity, &lab.token).await;
    lab.turn(&parent, complete()).await;
    lab.closed(&parent, "completed").await;
    lab.close().await;
}

#[tokio::test]
async fn an_imported_parent_whose_child_had_closed_goes_on_after_it() {
    for name in ["child-closed", "child-failed"] {
        let lab = Lab::new().await;
        let parent = export(name);
        accept(&lab.app, name, &parent).await;
        approve(&lab.app, name).await;
        // The next activity takes the step after the child and the wait.
        lab.turn(&parent, pay()).await;
        let [activity] = lab.events(&parent, "ActivityScheduled").await.try_into().unwrap();
        assert_eq!(activity["sequence"], 3, "{activity}");
        let activity = next(&lab.app, "activity", &lab.token).await;
        run_activity(&lab.app, name, &activity, &lab.token).await;
        lab.turn(&parent, complete()).await;
        lab.closed(&parent, "completed").await;
        lab.close().await;
    }
}

/// Workflow gives a child's failure one ID, and both exports name it.
#[tokio::test]
async fn a_failed_child_and_its_parent_import_in_either_order() {
    let (parent, child) = (export("child-failed"), export("child-failed.child-1.failed-1"));
    let failure = child["failures"][0]["id"].as_str().unwrap();
    assert_eq!(parent["failures"][0]["id"], failure);
    let owner: &'static str = format!("SELECT COUNT(*) FROM workflow_failures WHERE id='{failure}' AND workflow_run_id='{}'", child["workflow"]["run_id"].as_str().unwrap()).leak();
    for order in [[&child, &parent], [&parent, &child]] {
        let lab = Lab::new().await;
        for document in order {
            let (status, report) = import(&lab.app, "default", document).await;
            assert_eq!(status, StatusCode::CREATED, "{ROUTE}: {report}");
        }
        assert_eq!(task_retry::rows(&lab.database, "SELECT COUNT(*) FROM workflow_failures").await, 1);
        assert_eq!(task_retry::rows(&lab.database, owner).await, 1);
        // The parent's code reads the failure from its history.
        approve(&lab.app, "child-failed").await;
        let task = next(&lab.app, "workflow", &lab.token).await;
        let failed = task["history_events"].as_array().unwrap().iter().find(|event| event["event_type"] == "ChildRunFailed").unwrap();
        assert_eq!(failed["payload"]["failure_id"], failure);
        assert_eq!([&failed["payload"]["exception"]["class"], &failed["payload"]["exception"]["message"]], [&json!("RuntimeException"), &json!("broken")]);
        // A parent that fails too shows its child's failure once.
        let (status, reply) = finish_task(&lab.app, &task, json!([{"type":"fail_workflow","message":"stopped"}])).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let (_, run) = request(&lab.app, "GET", "/api/workflows/child-failed", json!({})).await;
        let failures: Vec<&Value> = run["failures"].as_array().unwrap().iter().map(|failure| &failure["message"]).collect();
        assert_eq!(failures, [&json!("broken"), &json!("stopped")], "{run}");
        lab.close().await;
    }
    // A parent that an earlier Server imported holds the child's ID.
    let lab = Lab::new().await;
    accept(&lab.app, "parent", &parent).await;
    lab.database.execute(sqlx::AssertSqlSafe(format!("INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,exception_class,message,file,created_at,updated_at) VALUES ('{failure}','{}','child_workflow_run','{}','child','RuntimeException','broken','','2026-12-22 00:00:00','2026-12-22 00:00:00')",
        parent["workflow"]["run_id"].as_str().unwrap(), child["workflow"]["run_id"].as_str().unwrap()))).await;
    let (status, report) = import(&lab.app, "default", &child).await;
    assert_eq!(status, StatusCode::CREATED, "{ROUTE}: {report}");
    assert_eq!(task_retry::rows(&lab.database, owner).await, 1);
    lab.close().await;
}

#[tokio::test]
async fn the_import_names_the_worker_a_child_policy_needs() {
    let lab = Lab::new().await;
    let warned = |report: &Value| report["eligibility"]["warnings"].as_array().unwrap().iter()
        .any(|warning| warning["rule"] == "open_run.child_cancellation_policy" && ["enableCooperativeCancellation: true", "Laravel"].iter()
            .all(|text| warning["message"].as_str().unwrap().contains(text)));
    for (child, parent, expected) in [("child-policies.child-1", "child-policies", true), ("child-of-parent", "child", false)] {
        accept(&lab.app, "child", &export(child)).await;
        let (status, report) = import(&lab.app, "default", &export(parent)).await;
        assert_eq!(status, StatusCode::CREATED, "{ROUTE}: {report}");
        assert_eq!(warned(&report), expected, "{report}");
    }
    lab.close().await;
}

#[tokio::test]
async fn an_imported_chain_of_children_finishes_from_the_bottom() {
    let lab = Lab::new().await;
    let [top, middle, bottom] = ["grandparent", "grandparent.child-1", "grandparent.child-2"].map(export);
    refuses(&lab.app, &middle, "open_run.child_not_imported", bottom["workflow"]["run_id"].as_str().unwrap()).await;
    for document in [&bottom, &middle, &top] {
        accept(&lab.app, "chain", document).await;
    }
    lab.finish_child(&bottom).await;
    lab.turn(&middle, complete()).await;
    lab.turn(&top, complete()).await;
    lab.closed(&top, "completed").await;
    lab.close().await;
}

#[tokio::test]
async fn an_imported_child_follows_its_parents_close_policy() {
    let lab = Lab::new().await;
    // `request_cancel`, from the parent's history.
    let (parent, child) = (export("child-policies"), export("child-policies.child-1"));
    accept(&lab.app, "child", &child).await;
    accept(&lab.app, "parent", &parent).await;
    let (status, reply) = request(&lab.app, "POST", "/api/workflows/child-policies/terminate", json!({"reason":"stop"})).await;
    assert!(status.is_success(), "{reply}");
    lab.closed(&parent, "terminated").await;
    lab.closed(&child, "cancelled").await;
    // The default, `abandon`, leaves the child running.
    let (parent, child) = (export("child"), export("child-of-parent"));
    accept(&lab.app, "child", &child).await;
    accept(&lab.app, "parent", &parent).await;
    let (status, reply) = request(&lab.app, "POST", "/api/workflows/child/terminate", json!({"reason":"stop"})).await;
    assert!(status.is_success(), "{reply}");
    lab.closed(&child, "waiting").await;
    lab.finish_child(&child).await;
    lab.close().await;
}

#[tokio::test]
async fn a_child_that_finishes_without_its_parent_here_closes_normally() {
    let lab = Lab::new().await;
    let child = export("child-of-parent");
    accept(&lab.app, "child", &child).await;
    lab.finish_child(&child).await;
    lab.close().await;
}

/// A parent that Server 3.73.0 and earlier imported has links but no call
/// rows. Its child's close writes them.
#[tokio::test]
async fn a_parent_an_older_server_imported_gets_its_childs_result() {
    let lab = Lab::new().await;
    let (parent, child) = (export("child"), export("child-of-parent"));
    accept(&lab.app, "child", &child).await;
    accept(&lab.app, "parent", &parent).await;
    lab.database.execute("DELETE FROM workflow_child_calls").await;
    lab.finish_child(&child).await;
    lab.turn(&parent, complete()).await;
    lab.closed(&parent, "completed").await;
    lab.close().await;
}

#[tokio::test]
async fn an_open_child_that_continued_in_the_source_application_is_refused() {
    let lab = Lab::new().await;
    refuses(&lab.app, &export("child-continued"), "open_run.child_continued", "continued as new").await;
    refuses(&lab.app, &export("child-continued.child-2"), "open_run.child_continued", "continued as new").await;
    let mut cancelled = export("child-closed");
    let events = cancelled["history_events"].as_array_mut().unwrap();
    events.iter_mut().find(|event| event["type"] == "ChildRunCompleted").unwrap()["type"] = json!("ChildRunCancelled");
    with_integrity(&mut cancelled);
    refuses(&lab.app, &cancelled, "open_run.child_workflow", "cancelled or terminated").await;
    // A closed run never continues, so its children don't matter.
    let (status, report) = import(&lab.app, "default", &export("child-of-parent")).await;
    assert_eq!(status, StatusCode::CREATED, "{ROUTE}: {report}");
    lab.close().await;
}
