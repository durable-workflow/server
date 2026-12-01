//! Server #1425: the native import keeps Workflow 2.47.0's target rules
//! (durable-workflow/workflow#1355, #1359). An instance has at most one live
//! run, and it is the current run; a run has at most one successor. Each
//! test runs on the selected execution backend (SQLite, PostgreSQL or MySQL).
use super::workflow_import_fences::{CREATED_AT, bundle, fresh_id, import, refused, run_of};
use super::*;

/// `template` imported into `instance` as run `number`, current or not,
/// continuing from `predecessor` when one is named.
fn run(template: &str, instance: &str, number: i64, current: bool, predecessor: Option<&str>) -> Value {
    bundle(template, instance, &[], |document| {
        document["workflow"]["run_number"] = json!(number);
        document["workflow"]["is_current_run"] = json!(current);
        if let Some(predecessor) = predecessor {
            started(document)["continued_from_run_id"] = json!(predecessor);
        }
    })
}

fn started(document: &mut Value) -> &mut Value {
    let events = document["history_events"].as_array_mut().unwrap();
    &mut events.iter_mut().find(|event| event["type"] == "WorkflowStarted").unwrap()["payload"]
}

async fn imported(app: &Router, document: &Value) -> String {
    let (status, report) = import(app, "default", document).await;
    assert_eq!(status, StatusCode::CREATED, "{report}");
    run_of(document)
}

async fn current_run(app: &Router, instance: &str) -> String {
    let path = format!("/api/workflows/{instance}");
    let (status, body) = namespaces::scoped(app, "default", "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["run_id"].as_str().unwrap_or_else(|| panic!("{body}")).to_owned()
}

/// A refusal leaves nothing behind: the run is unknown afterwards.
async fn refused_without_rows(app: &Router, document: &Value, rule: &str, text: &str) {
    let (status, report) = import(app, "default", document).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{report}");
    refused(&report, rule, text);
    let path = format!("/api/workflows/{}/runs/{}", document["workflow"]["instance_id"].as_str().unwrap(), run_of(document));
    let (status, body) = namespaces::scoped(app, "default", "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn an_import_never_displaces_a_live_current_run() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let instance = "wi-live-current-run";
    let live = imported(&app, &run("running", instance, 3, true, None)).await;
    // Becoming current, live or closed; outranking by run number; and
    // continuing from the live run as if it had closed.
    for document in [
        run("running", instance, 4, true, None),
        run("terminated", instance, 2, true, None),
        run("terminated", instance, 4, false, None),
        run("terminated", instance, 2, false, Some(&live)),
    ] {
        refused_without_rows(&app, &document, "target.live_current_run", &live).await;
    }
    // A dry run gives the same answer.
    let document = run("terminated", instance, 4, false, None);
    let (status, report) =
        namespaces::scoped(&app, "default", "POST", "/api/workflows/import/embedded-v2", json!({"bundle": document, "dry_run": true}))
            .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{report}");
    refused(&report, "target.live_current_run", "is still pending");
    // An older closed run can still be added beside the live one.
    imported(&app, &run("terminated", instance, 1, false, None)).await;
    assert_eq!(current_run(&app, instance).await, live);
}

#[tokio::test]
async fn a_closed_current_run_is_still_replaced() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let instance = "wi-closed-current-run";
    let closed = imported(&app, &run("terminated", instance, 1, true, None)).await;
    let next = imported(&app, &run("running", instance, 2, true, Some(&closed))).await;
    assert_eq!(current_run(&app, instance).await, next);
}

#[tokio::test]
async fn a_run_has_at_most_one_successor() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let instance = "wi-one-successor";
    let first = imported(&app, &run("terminated", instance, 1, true, None)).await;
    let live = imported(&app, &run("running", instance, 3, true, Some(&first))).await;
    // Run 2 does not outrank the live run 3, but run 1 already continued.
    for dry_run in [true, false] {
        let document = run("terminated", instance, 2, false, Some(&first));
        let (status, report) = namespaces::scoped(&app, "default", "POST", "/api/workflows/import/embedded-v2",
            json!({"bundle": document, "dry_run": dry_run})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{report}");
        refused(&report, "target.predecessor_has_successor", &format!("[{first}] already has successor run [{live}]"));
    }
    assert_eq!(current_run(&app, instance).await, live);
}

#[tokio::test]
async fn a_pointer_outside_the_instance_is_refused() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let other = imported(&app, &run("terminated", "wi-pointer-other", 1, true, None)).await;
    let instance = "wi-pointer-target";
    imported(&app, &run("terminated", instance, 1, true, None)).await;
    // A pointer naming another instance's run, then a run that does not exist.
    database.forge("UPDATE workflow_instances SET current_run_id=$1 WHERE id=$2", &[&other, instance]).await;
    refused_without_rows(&app, &run("terminated", instance, 2, false, None), "target.current_run_changed", "Retry the import").await;
    let missing = fresh_id()[..26].to_owned();
    database.forge("UPDATE workflow_instances SET current_run_id=$1 WHERE id=$2", &[&missing, instance]).await;
    refused_without_rows(&app, &run("terminated", instance, 2, false, None), "target.current_run_missing", &missing).await;
}

/// A continued run as the engine writes it: `WorkflowStarted` first, with
/// a recorded build transition, and a continue-as-new link from `predecessor`.
fn continued(template: &str, instance: &str, number: i64, current: bool, predecessor: &str) -> Value {
    bundle(template, instance, &[], |document| {
        document["workflow"]["run_number"] = json!(number);
        document["workflow"]["is_current_run"] = json!(current);
        let events = document["history_events"].as_array_mut().unwrap();
        events.retain(|event| event["type"] != "StartAccepted");
        for event in events.iter_mut() {
            event["sequence"] = json!(event["sequence"].as_i64().unwrap() - 1);
        }
        let payload = started(document);
        payload["continued_from_run_id"] = json!(predecessor);
        payload["build_transition"] =
            json!({"resolution":"inherited","from_compatibility":null,"to_compatibility":null});
        let parent = json!({"id":fresh_id()[..26].to_owned(),"type":"continue_as_new","sequence":1,"is_primary_parent":true,
            "created_at":CREATED_AT,"parent_workflow_instance_id":instance,"parent_workflow_run_id":predecessor});
        document["links"]["parents"] = json!([parent]);
    })
}

#[tokio::test]
async fn successor_resolution_prefers_a_live_run_over_row_order() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let instance = "wi-successor-order";
    let first = imported(&app, &run("terminated", instance, 1, true, None)).await;
    database.forge("UPDATE workflow_runs SET closed_reason='continued' WHERE id=$1", &[&first]).await;
    // Closed run 2 continues first. Inconsistent data then gives run 1 a
    // second, live successor: the import refuses that, so forge it from a
    // placeholder predecessor.
    let closed = imported(&app, &continued("terminated", instance, 2, false, &first)).await;
    let placeholder = fresh_id()[..26].to_owned();
    let live = imported(&app, &continued("running", instance, 3, true, &placeholder)).await;
    let rewrite = match &database {
        TestDatabase::Postgres { .. } => "UPDATE workflow_history_events SET payload=REPLACE(payload::text,$1,$2)::json WHERE workflow_run_id=$3 AND event_type='WorkflowStarted'",
        _ => "UPDATE workflow_history_events SET payload=REPLACE(payload,$1,$2) WHERE workflow_run_id=$3 AND event_type='WorkflowStarted'",
    };
    assert_eq!(database.forge(rewrite, &[&placeholder, &first, &live]).await, 1);
    let link = fresh_id()[..26].to_owned();
    database.forge("INSERT INTO workflow_links(id,link_type,sequence,parent_workflow_instance_id,parent_workflow_run_id,child_workflow_instance_id,child_workflow_run_id) VALUES ($1,'continue_as_new',1,$2,$3,$4,$5)",
        &[&link, instance, &first, instance, &live]).await;
    let path = format!("/api/workflows/{instance}/runs/{first}/observation");
    let (status, observation) = namespaces::scoped(&app, "default", "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{observation}");
    assert_eq!(observation["continue_as_new_build_transitions"]["to_successor"]["run_id"], json!(live), "{observation} (closed {closed})");
}
