use super::workflow_import_fences::{bundle, with_integrity};
use super::*;

const ROUTE: &str = "/api/workflows/import/history";
const SCHEMA: &str = "durable-workflow.portable.history-export";

fn controls() -> [(Value, Value); 2] {
    [false, true].map(|tracked| {
        let legacy = bundle("rich", "portable-envelope-control", &[], |document| {
            if tracked {
                document["schema_version"] = json!(3);
                document["workflow_task_turns"] = json!([{"turn_sequence":1,
                    "history_start_sequence":2,"history_end_sequence":12}]);
                document["workflow_task_turn_inputs"] = json!([]);
            }
        });
        let mut replay_body = legacy.clone();
        let body = replay_body.as_object_mut().unwrap();
        for key in ["schema", "schema_version", "integrity"] {
            body.remove(key);
        }
        let mut envelope = json!({"schema":SCHEMA,"schema_version":1,"replay_body":replay_body});
        with_integrity(&mut envelope);
        (legacy, envelope)
    })
}

fn has_finding(report: &Value, rule: &str) -> bool {
    report["format_verification"]["findings"].as_array().unwrap()
        .iter().any(|finding| finding["rule"] == rule)
}

fn assert_not_runnable(report: &Value) {
    assert_eq!(report["schema"], "durable-workflow.portable.history-import.report");
    assert_eq!(report["eligibility"]["eligible"], false);
    assert_eq!(report["eligibility"]["errors"][0]["rule"], "portable_history.live_import_unavailable");
    assert!(report["rows"].as_object().unwrap().values().all(|count| count == 0));
}

#[tokio::test]
async fn portable_history_envelope_dry_run_checks_format_without_admitting_a_run() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for (legacy, control) in controls() {
        let (status, report) = request(&app, "POST", ROUTE,
            json!({"bundle":control, "dry_run":true})).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert_eq!(report["status"], "dry_run");
        assert_eq!(report["format_verification"]["status"], "ok", "{report}");
        assert_eq!(report["format_verification"]["integrity"]["checksum_matches"], true);
        assert_not_runnable(&report);

        let (status, report) = request(&app, "POST", ROUTE, json!({"bundle":control})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{report}");
        assert_eq!(report["status"], "rejected");
        assert_eq!(report["format_verification"]["status"], "ok");
        assert_not_runnable(&report);
        assert!(runtime.import_existing_run(legacy["workflow"]["run_id"].as_str().unwrap()).await.unwrap().is_none());
    }
    runtime.close().await;
}

#[tokio::test]
async fn portable_history_envelope_binds_schema_revision_and_nested_body() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (_, control) = controls()[1].clone();
    for (field, replacement, rule) in [
        ("schema", json!("durable-workflow.v2.history-export"), "bundle.schema_unexpected"),
        ("schema_version", json!(2), "bundle.schema_version_unsupported"),
        ("replay_body", {
            let mut body = control["replay_body"].clone();
            body["history_events"][0]["payload"]["message"] = json!("changed after export");
            body
        }, "integrity.checksum_mismatch"),
    ] {
        let mut changed = control.clone();
        changed[field] = replacement;
        let (status, report) = request(&app, "POST", ROUTE, json!({"bundle":changed,"dry_run":true})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{report}");
        assert_eq!(report["format_verification"]["status"], "failed");
        assert!(has_finding(&report, rule), "{report}");
        assert!(has_finding(&report, "integrity.checksum_mismatch"), "{report}");
        assert_not_runnable(&report);
    }

    let mut flattened = control.clone();
    flattened["history_events"] = control["replay_body"]["history_events"].clone();
    with_integrity(&mut flattened);
    let (status, report) = request(&app, "POST", ROUTE, json!({"bundle":flattened,"dry_run":true})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{report}");
    assert_eq!(report["format_verification"]["integrity"]["checksum_matches"], true);
    assert!(has_finding(&report, "bundle.unexpected_envelope_fields"), "{report}");
    assert_not_runnable(&report);
    runtime.close().await;
}
