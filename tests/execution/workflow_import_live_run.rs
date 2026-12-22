//! Server #1425: the native import keeps the target rules of Workflow's
//! import as of durable-workflow/workflow#1360 (#1355 and #1359). An instance
//! has at most one live run, and run resolution selects it; a run has at most
//! one successor. Each test runs on the selected execution backend (SQLite,
//! PostgreSQL or MySQL).
use super::workflow_import_fences::{CREATED_AT, bundle, fresh_id, import, refused, run_of};
use super::*;

const ROUTE: &str = "/api/workflows/import/embedded-v2";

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

/// A continue-as-new parent link from `predecessor`, as an export carries it.
fn parent_link(instance: &str, predecessor: &str) -> Value {
    json!({"id":fresh_id()[..26].to_owned(),"type":"continue_as_new","sequence":1,"is_primary_parent":true,
        "created_at":CREATED_AT,"parent_workflow_instance_id":instance,"parent_workflow_run_id":predecessor})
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

/// A dry run and then the write both refuse with `rule`, and the write leaves
/// nothing behind: the run is unknown afterwards.
async fn refused_without_rows(app: &Router, document: &Value, rule: &str, text: &str) {
    for dry_run in [true, false] {
        let (status, report) =
            namespaces::scoped(app, "default", "POST", ROUTE, json!({"bundle": document, "dry_run": dry_run})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "dry_run={dry_run}: {report}");
        refused(&report, rule, text);
    }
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
    // continuing from the live run, which would make the import the lineage
    // tail over it.
    for document in [
        run("running", instance, 4, true, None),
        run("terminated", instance, 2, true, None),
        run("terminated", instance, 4, false, None),
        run("terminated", instance, 2, false, Some(&live)),
    ] {
        refused_without_rows(&app, &document, "target.live_current_run", &live).await;
    }
    // An older closed run can still be added beside the live one.
    imported(&app, &run("terminated", instance, 1, false, None)).await;
    assert_eq!(current_run(&app, instance).await, live);
}

#[tokio::test]
async fn a_closed_lineage_tail_beside_a_live_run_is_refused() {
    // Probe (a): live run 5 is current and closed run 1 exists. Closed run 2
    // continued from run 1 would become the lineage tail over run 5.
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let instance = "wi-closed-lineage-tail";
    let first = imported(&app, &run("terminated", instance, 1, true, None)).await;
    let live = imported(&app, &run("running", instance, 5, true, None)).await;
    refused_without_rows(&app, &run("terminated", instance, 2, false, Some(&first)), "target.live_current_run", &live).await;
    assert_eq!(current_run(&app, instance).await, live);
}

#[tokio::test]
async fn a_closed_run_that_leaves_a_higher_closed_run_resolved_is_refused() {
    // Probe (b): closed run 3 already outranks live current run 2, so adding
    // closed run 1 leaves run resolution selecting run 3, not the live run.
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let instance = "wi-higher-closed-run";
    imported(&app, &run("terminated", instance, 3, true, None)).await;
    // Importing live run 2 as current is itself refused now (next test), so
    // forge the inconsistent state from a closed run 2.
    let live = imported(&app, &run("terminated", instance, 2, false, None)).await;
    database.forge("UPDATE workflow_runs SET status='running',closed_at=NULL WHERE id=$1", &[&live]).await;
    database.forge("UPDATE workflow_instances SET current_run_id=$1 WHERE id=$2", &[&live, instance]).await;
    refused_without_rows(&app, &run("terminated", instance, 1, false, None), "target.live_current_run", &live).await;
    assert_eq!(current_run(&app, instance).await, live);
}

#[tokio::test]
async fn a_live_run_that_resolution_would_not_select_is_refused() {
    // durable-workflow/workflow#1361: live run 2 imported as current beside
    // closed run 3 would leave resolution selecting run 3.
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let instance = "wi-unselected-live-import";
    let closed = imported(&app, &run("terminated", instance, 3, true, None)).await;
    refused_without_rows(&app, &run("running", instance, 2, true, None), "target.live_current_run",
        &format!("but run [{closed}] would still resolve")).await;
    assert_eq!(current_run(&app, instance).await, closed);
}

#[tokio::test]
async fn a_lineage_tail_that_reuses_a_closed_run_number_is_refused_as_displacing_the_live_run() {
    // One answer on both engines (durable-workflow/workflow#1361): the target
    // rule answers before the run-number constraint, in the dry run and the
    // write.
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let instance = "wi-reused-run-number";
    imported(&app, &run("terminated", instance, 1, true, None)).await;
    let live = imported(&app, &run("running", instance, 3, true, None)).await;
    refused_without_rows(&app, &run("terminated", instance, 1, false, Some(&live)), "target.live_current_run", &live).await;
    assert_eq!(current_run(&app, instance).await, live);
}

#[tokio::test]
async fn a_child_retry_after_the_child_continued_as_new_stays_current() {
    // durable-workflow/workflow#1366: run 1 continued to run 2, run 2 failed,
    // and the imported run 3 retries run 2. The retry names run 2 only
    // through retry_of_child_workflow_run_id, which resolution follows.
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let instance = "wi-child-retry-after-continue";
    let first = imported(&app, &run("terminated", instance, 1, true, None)).await;
    let failed = imported(&app, &run("terminated", instance, 2, false, Some(&first))).await;
    let retry = imported(&app, &bundle("running", instance, &[], |document| {
        document["workflow"]["run_number"] = json!(3);
        started(document)["retry_of_child_workflow_run_id"] = json!(failed);
    }))
    .await;
    assert_eq!(current_run(&app, instance).await, retry);
}

#[tokio::test]
async fn a_reused_run_number_is_refused_in_a_dry_run_and_the_write() {
    // durable-workflow/workflow#1361: no live run is displaced, but closed
    // run 1 already has the number.
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let instance = "wi-reused-number-closed";
    let closed = imported(&app, &run("terminated", instance, 1, true, None)).await;
    refused_without_rows(&app, &run("terminated", instance, 1, false, None), "target.run_number_conflict", &closed).await;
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
    refused_without_rows(&app, &run("terminated", instance, 2, false, Some(&first)), "target.predecessor_has_successor",
        &format!("[{first}] already has successor run [{live}]")).await;
    // A predecessor named only by a later WorkflowStarted counts too.
    let later = bundle("terminated", instance, &[], |document| {
        document["workflow"]["run_number"] = json!(2);
        document["workflow"]["is_current_run"] = json!(false);
        let events = document["history_events"].as_array_mut().unwrap();
        let position = events.iter().position(|event| event["type"] == "WorkflowStarted").unwrap();
        let mut second = events[position].clone();
        second["id"] = json!(fresh_id()[..26].to_owned());
        second["payload"]["continued_from_run_id"] = json!(first);
        events.insert(position + 1, second);
        for (index, event) in events.iter_mut().enumerate() {
            event["sequence"] = json!(index + 1);
        }
        document["workflow"]["last_history_sequence"] = json!(events.len());
    });
    refused_without_rows(&app, &later, "target.predecessor_has_successor", &format!("[{first}] already has successor run [{live}]")).await;
    assert_eq!(current_run(&app, instance).await, live);
}

#[tokio::test]
async fn a_continue_as_new_link_alone_is_not_a_successor() {
    // Probe (d): Workflow counts only WorkflowStarted claims. Run 2 carries a
    // continue-as-new link from run 1 but no claim, so run 3 may claim run 1.
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let instance = "wi-link-only-successor";
    let first = imported(&app, &run("terminated", instance, 1, true, None)).await;
    imported(&app, &bundle("terminated", instance, &[], |document| {
        document["workflow"]["run_number"] = json!(2);
        document["workflow"]["is_current_run"] = json!(false);
        document["links"]["parents"] = json!([parent_link(instance, &first)]);
    }))
    .await;
    imported(&app, &run("terminated", instance, 3, false, Some(&first))).await;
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

/// A closed continued run as the engine writes it: `WorkflowStarted` first,
/// with a recorded build transition, and a continue-as-new link from
/// `predecessor`.
fn continued(instance: &str, number: i64, predecessor: &str) -> Value {
    bundle("terminated", instance, &[], |document| {
        document["workflow"]["run_number"] = json!(number);
        document["workflow"]["is_current_run"] = json!(false);
        let events = document["history_events"].as_array_mut().unwrap();
        events.retain(|event| event["type"] != "StartAccepted");
        for event in events.iter_mut() {
            event["sequence"] = json!(event["sequence"].as_i64().unwrap() - 1);
        }
        let payload = started(document);
        payload["continued_from_run_id"] = json!(predecessor);
        payload["build_transition"] = json!({"resolution":"inherited","from_compatibility":null,"to_compatibility":null});
        document["links"]["parents"] = json!([parent_link(instance, predecessor)]);
    })
}

#[tokio::test]
async fn successor_resolution_prefers_a_live_run_then_run_order_over_row_order() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    // Two successors of closed run 1, as (run number, live), in write order.
    // A live run wins over a higher closed one whichever is written first;
    // between closed runs the higher run number wins either way.
    for (index, (written_first, written_second, expected)) in [
        ((3, false), (2, true), 1),
        ((2, true), (3, false), 0),
        ((2, false), (3, false), 1),
        ((3, false), (2, false), 0),
    ]
    .into_iter()
    .enumerate()
    {
        let instance = format!("wi-successor-order-{index}");
        let first = imported(&app, &run("terminated", &instance, 1, true, None)).await;
        database.forge("UPDATE workflow_runs SET closed_reason='continued' WHERE id=$1", &[&first]).await;
        // The first successor imports as written. The import refuses a second
        // successor, so the second names a placeholder predecessor that is
        // then rewritten to run 1, with its link.
        let one = imported(&app, &continued(&instance, written_first.0, &first)).await;
        let placeholder = fresh_id()[..26].to_owned();
        let two = imported(&app, &continued(&instance, written_second.0, &placeholder)).await;
        let rewrite = match &database {
            TestDatabase::Postgres { .. } => "UPDATE workflow_history_events SET payload=REPLACE(payload::text,$1,$2)::json WHERE workflow_run_id=$3 AND event_type='WorkflowStarted'",
            _ => "UPDATE workflow_history_events SET payload=REPLACE(payload,$1,$2) WHERE workflow_run_id=$3 AND event_type='WorkflowStarted'",
        };
        assert_eq!(database.forge(rewrite, &[&placeholder, &first, &two]).await, 1);
        let link = fresh_id()[..26].to_owned();
        database.forge("INSERT INTO workflow_links(id,link_type,sequence,parent_workflow_instance_id,parent_workflow_run_id,child_workflow_instance_id,child_workflow_run_id) VALUES ($1,'continue_as_new',1,$2,$3,$4,$5)",
            &[&link, &instance, &first, &instance, &two]).await;
        for (successor, (_, live)) in [(&one, written_first), (&two, written_second)] {
            if live {
                database.forge("UPDATE workflow_runs SET status='running',closed_at=NULL WHERE id=$1", &[successor]).await;
            }
        }
        let successors = [one, two];
        let path = format!("/api/workflows/{instance}/runs/{first}/observation");
        let (status, observation) = namespaces::scoped(&app, "default", "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{observation}");
        assert_eq!(observation["continue_as_new_build_transitions"]["to_successor"]["run_id"], json!(successors[expected]),
            "case {index}: {observation}");
    }
}

/// The v1 carrier gates the run to capable workers, with a run diagnostic
/// and an explicit query refusal while none is active. Present evidence,
/// including null or an unknown schema, needs a worker that interprets its
/// replay semantics. A history with an absent carrier retains legacy routing.
/// The import refuses an open run with a condition wait (Server #2037), so the
/// events take their types after it, as in a run imported before that.
#[tokio::test]
async fn live_import_routes_a_recorded_condition_clock_to_a_capable_replayer() {
    for clock in [
        None,
        Some(json!({"schema":"durable-workflow.condition-wait-resolution-clock/v1","resolved_at":"2026-10-24T14:46:00.123456Z"})),
        Some(json!({"schema":"durable-workflow.condition-wait-resolution-clock/v2","resolved_at":"2026-10-24T14:46:00.123456Z"})),
        Some(json!({"schema":"durable-workflow.condition-wait-resolution-clock/v1","resolved_at":"2026-10-24T14:46:00Z"})),
        Some(json!("2026-10-24T14:46:00.123456Z")),
        Some(Value::Null),
    ] {
        route_imported_condition_clock(clock).await;
    }
}

async fn route_imported_condition_clock(clock: Option<Value>) {
    const CLOCK: &str = "condition_wait_resolution_clock";
    const RECORDED_AT: &str = "2026-10-24T14:46:00.123456Z";
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let document = bundle("running", "wi-condition-clock", &[], |document| {
        let wait = fresh_id();
        let events = document["history_events"].as_array_mut().unwrap();
        events.push(json!({
            "id":fresh_id(), "sequence":3, "type":"SideEffectRecorded",
            "recorded_at":CREATED_AT, "workflow_task_id":null, "workflow_command_id":null,
            "payload":{"condition_wait_id":wait, "sequence":1},
        }));
        let mut satisfied = json!({"condition_wait_id":wait, "sequence":1});
        if let Some(clock) = &clock {
            satisfied[CLOCK] = clock.clone();
        }
        events.push(json!({
            "id":fresh_id(), "sequence":4, "type":"SideEffectRecorded",
            "recorded_at":RECORDED_AT, "workflow_task_id":null, "workflow_command_id":null,
            "payload":satisfied,
        }));
        document["workflow"]["last_history_sequence"] = json!(4);
        document["workflow"]["last_progress_at"] = json!(RECORDED_AT);
    });
    let run = imported(&app, &document).await;
    for (sql, kind) in [
        ("UPDATE workflow_history_events SET event_type=$1 WHERE workflow_run_id=$2 AND sequence=3", "ConditionWaitOpened"),
        ("UPDATE workflow_history_events SET event_type=$1 WHERE workflow_run_id=$2 AND sequence=4", "ConditionWaitSatisfied"),
    ] {
        assert_eq!(database.forge(sql, &[kind, &run]).await, 1);
    }

    let register = async |worker: &str, flags: Value| {
        let (status, result) = request(&app, "POST", "/api/worker/register", json!({
            "worker_id":worker, "task_queue":"q-src", "runtime":"rust",
            "supported_workflow_types":["parity.import"], "capabilities":flags,
        })).await;
        assert_eq!(status, StatusCode::CREATED, "{result}");
    };
    let poll = async |worker: &str| {
        let (status, result) = request(&app, "POST", "/api/worker/workflow-tasks/poll", json!({
            "worker_id":worker, "task_queue":"q-src", "timeout_seconds":0,
        })).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        result["task"].clone()
    };
    let clock_findings = async || {
        let (status, debug) = request(&app, "GET", "/api/workflows/wi-condition-clock/debug", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{debug}");
        debug["findings"].as_array().unwrap().iter()
            .filter(|finding| finding["code"] == "condition_wait_resolution_clock_worker_unavailable")
            .cloned().collect::<Vec<_>>()
    };
    register("legacy-import", json!(["query_tasks"])).await;
    let claimed = if clock.is_some() {
        assert!(poll("legacy-import").await.is_null(), "{clock:?}");
        let findings = clock_findings().await;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0]["required_capability"], CLOCK);
        assert_eq!(findings[0]["active_workflow_type_worker_count"], 1);
        let (status, refused) = request(&app, "POST", "/api/workflows/wi-condition-clock/query/state",
            json!({"input":[]})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["reason"], "query_worker_condition_wait_resolution_clock_unsupported", "{refused}");
        register("clock-import", json!([CLOCK])).await;
        assert!(clock_findings().await.is_empty());
        poll("clock-import").await
    } else {
        assert!(clock_findings().await.is_empty(), "{clock:?}");
        poll("legacy-import").await
    };
    assert_eq!(claimed["run_id"], run, "{clock:?}: {claimed}");
    let events = claimed["history_events"].as_array().unwrap();
    let opening = events.iter().find(|event| event["event_type"] == "ConditionWaitOpened").unwrap();
    assert!(opening["payload"].get("condition_wait_resolution_clock_policy").is_none());
    let event = events.iter().find(|event| event["event_type"] == "ConditionWaitSatisfied").unwrap();
    assert_eq!(event["payload"].get(CLOCK), clock.as_ref());
    assert!(claimed.get(CLOCK).is_none(), "{claimed}");

    runtime.close().await;
    database.remove().await;
}
