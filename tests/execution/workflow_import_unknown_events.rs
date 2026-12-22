//! Server #1910: an embedded v2 import refuses a bundle holding an event type
//! the Server does not carry, instead of dropping the event as Workflow
//! does. The two Workflow types native never records, `ActivityOutcomeRejected`
//! and `ServiceOperationScheduled`, import unchanged in a closed run only. Each test runs on the selected
//! execution backend (SQLite, PostgreSQL or MySQL).
use super::workflow_import_fences::{CREATED_AT, bundle, fresh_id, import, refused, run_of};
use super::*;

const ROUTE: &str = "/api/workflows/import/embedded-v2";

/// The fixture's `template` imported into `instance`, with an event of each
/// `(type, payload)` appended to its history.
fn with_events(template: &str, instance: &str, events: &[(Value, Value)]) -> Value {
    bundle(template, instance, &[], |document| {
        let history = document["history_events"].as_array_mut().unwrap();
        let mut sequence = history.len() as i64;
        for (kind, payload) in events {
            sequence += 1;
            history.push(json!({"id":fresh_id(),"sequence":sequence,"type":kind,"recorded_at":CREATED_AT,
                "workflow_task_id":null,"workflow_command_id":null,"payload":payload}));
        }
        document["workflow"]["last_history_sequence"] = json!(sequence);
    })
}

/// A dry run and then the write both refuse with `rule`, and the run is
/// unknown afterwards.
async fn refused_without_rows(app: &Router, document: &Value, rule: &str, text: &str) -> Value {
    let mut last = Value::Null;
    for dry_run in [true, false] {
        let (status, report) =
            namespaces::scoped(app, "default", "POST", ROUTE, json!({"bundle": document, "dry_run": dry_run})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "dry_run={dry_run}: {report}");
        refused(&report, rule, text);
        last = report;
    }
    let path = format!("/api/workflows/{}/runs/{}", document["workflow"]["instance_id"].as_str().unwrap(), run_of(document));
    let (status, body) = namespaces::scoped(app, "default", "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    last
}

/// Imports `document` and returns the stored history of its run.
async fn imported_history(app: &Router, document: &Value) -> Vec<Value> {
    let (status, report) = import(app, "default", document).await;
    assert_eq!(status, StatusCode::CREATED, "{report}");
    let history = run_history(app, &document["workflow"]["instance_id"], &document["workflow"]["run_id"]).await;
    history.as_array().unwrap().clone()
}

/// The stored events of `kind`, as `(sequence, payload)`.
fn stored(history: &[Value], kind: &str) -> Vec<(i64, Value)> {
    history.iter().filter(|event| event["event_type"] == kind)
        .map(|event| (event["sequence"].as_i64().unwrap(), event["payload"].clone())).collect()
}

/// The stored sequences run 1..=n with no gap.
fn contiguous(history: &[Value]) {
    let sequences: Vec<i64> = history.iter().map(|event| event["sequence"].as_i64().unwrap()).collect();
    assert_eq!(sequences, (1..=history.len() as i64).collect::<Vec<_>>(), "{history:?}");
}

fn outcome_rejection() -> Value {
    json!({"activity_execution_id":"01jactivityexecution000001","activity_attempt_id":"01jactivityattempt00000001",
        "attempt_number":1,"lease_owner":"worker-a","outcome":"completed","reason":"attempt_not_current",
        "observed_at":CREATED_AT})
}

fn scheduled_operation(codec: &str) -> Value {
    json!({"sequence":1,"service_call_id":"01jservicecall000000000001","endpoint_name":"billing",
        "service_name":"invoices","operation_name":"issue","status":"pending",
        "request_payload":{"codec":codec,"blob":"AA=="},"response_payload":null})
}

#[tokio::test]
async fn an_event_type_the_server_does_not_carry_is_refused_not_dropped() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for (template, instance) in [("running", "wi-unknown-live"), ("terminated", "wi-unknown-closed")] {
        let document = with_events(template, instance, &[
            (json!("FutureHistoryEvent"), json!({"sequence":1})),
            (json!("ActivityOutcomeRejected"), outcome_rejection()),
            (json!("LaterHistoryEvent"), json!({})),
            (json!("FutureHistoryEvent"), json!({"sequence":2})),
        ]);
        let report = refused_without_rows(&app, &document, "history_events.event_type_unsupported",
            "does not import: \"FutureHistoryEvent\", \"LaterHistoryEvent\".").await;
        let errors = report["eligibility"]["errors"].as_array().unwrap();
        let found: Vec<&Value> = errors.iter().filter(|error| error["rule"] == "history_events.event_type_unsupported").collect();
        assert_eq!(found.len(), 1, "{report}");
        assert!(!found[0]["message"].as_str().unwrap().contains("ActivityOutcomeRejected"), "{report}");
    }
}

#[tokio::test]
async fn a_scheduled_service_operation_imports_only_in_a_closed_run() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let operation = |template: &str, instance: &str, codec: &str| {
        with_events(template, instance, &[(json!("ServiceOperationScheduled"), scheduled_operation(codec))])
    };

    // A live run: native would never run the scheduled call.
    refused_without_rows(&app, &operation("running", "wi-operation-live", "avro"),
        "history_events.service_operation_scheduled", "history_events.2 schedules a service operation in an open run").await;
    // A closed run's request payload still needs a codec native replays.
    refused_without_rows(&app, &operation("terminated", "wi-operation-json", "json"),
        "payload_codec.unsupported", "history_events.4.payload.request_payload.codec").await;

    // A closed run keeps the event unchanged, at its own sequence.
    let document = operation("terminated", "wi-operation-closed", "avro");
    let history = imported_history(&app, &document).await;
    contiguous(&history);
    assert_eq!(stored(&history, "ServiceOperationScheduled"), [(5, scheduled_operation("avro"))], "{history:?}");
}

#[tokio::test]
async fn an_activity_outcome_rejection_is_carried_unchanged() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let closed = with_events("terminated", "wi-rejection-closed", &[(json!("ActivityOutcomeRejected"), outcome_rejection())]);
    let history = imported_history(&app, &closed).await;
    contiguous(&history);
    assert_eq!(stored(&history, "ActivityOutcomeRejected"), [(5, outcome_rejection())], "{history:?}");

    // No open run with the audit has been shown to finish (Server #2037).
    let open = with_events("running", "wi-rejection-live", &[(json!("ActivityOutcomeRejected"), outcome_rejection())]);
    refused_without_rows(&app, &open, "open_run.history_unproven", "\"ActivityOutcomeRejected\"").await;
}
