use super::*;

async fn dashboard(app: &Router, path: &str) -> Value {
    let (status, body) = request(app, "GET", path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["namespace"], "default");
    body["dashboard"].clone()
}

// Published PHP's operator dashboard summarizes the namespace's runs from
// their summaries; the bounded variant skips the history audits.
#[tokio::test]
async fn operator_dashboard_summarizes_runs_like_php() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!([])).await;
    for workflow in ["done", "broken", "open"] {
        start(&app, workflow).await;
    }
    let done = poll(&app, "worker", "workflow").await;
    let (status, body) = finish_task(&app, &done, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let broken = poll(&app, "worker", "workflow").await;
    let (status, body) = finish_task(&app, &broken, json!([{"type":"fail_workflow","message":"boom","exception_class":"RuntimeException"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let bounded = dashboard(&app, "/api/system/operator-dashboard/bounded").await;
    assert_eq!(bounded["flows"], 3);
    assert_eq!(bounded["flows_past_hour"], 3);
    assert_eq!(bounded["flows_per_minute"], json!(0.05));
    assert_eq!(bounded["failed_flows_past_week"], 1);
    assert_eq!(bounded["fleet_overview"]["current"], json!({"running":1,"failed":1}));
    assert_eq!(bounded["fleet_overview"]["trends"]["hour"], json!({"completed":1,"failed":1}));
    let health = &bounded["workflow_type_health"][0];
    assert_eq!(health["workflow_type"], "echo");
    assert_eq!(health["total_runs"], 3);
    assert_eq!(health["pass_rate"], json!(50.0));
    assert_eq!(health["error_count"], 1);
    assert_eq!(health["status_breakdown"], json!({"completed":1,"failed":1,"cancelled":0,"terminated":0}));
    assert_eq!(bounded["needs_attention"], json!({"alerts":[],"total_alerts":0,"has_critical":false}));
    let series = &bounded["fleet_trends_series"];
    assert_eq!(series["timestamps"].as_array().unwrap().len(), 169);
    assert_eq!(series["completed"].as_array().unwrap().iter().filter_map(Value::as_i64).sum::<i64>(), 1);
    assert_eq!(series["failed"].as_array().unwrap().iter().filter_map(Value::as_i64).sum::<i64>(), 1);
    assert_eq!(bounded["workflow_scope"], json!({"namespace":"default","workflow_types":null,"all_workflow_types":true}));
    assert!(bounded["time_windows"]["recent_hour_from"].as_str().unwrap().ends_with("+00:00"));
    // The longest-running open wait is the run still waiting on its task.
    let waiting = &bounded["max_wait_time_workflow"];
    assert_eq!(waiting["instance_id"], "open");
    assert_eq!(waiting["is_terminal"], false);
    assert_eq!(waiting["exceptions_count"], 0);
    assert!(waiting["is_current_run"].is_boolean());
    let metrics = &bounded["operator_metrics"];
    assert_eq!(metrics["history_audit_evaluation"], "not_requested");
    assert!(metrics["command_contracts"].as_object().unwrap().values().all(Value::is_null));
    assert_eq!(metrics["capacity_evidence"]["available"], false);
    let full = dashboard(&app, "/api/system/operator-dashboard").await;
    assert_eq!(full["flows"], 3);
    assert!(full["operator_metrics"].get("history_audit_evaluation").is_none());
    // Of three workers that went silent, one signed off and the lease of another
    // was recovered, so its registration is over. Only the third needs a look.
    for worker in ["signed-off", "recovered"] {
        register(&app, worker, json!(["echo"]), json!([])).await;
    }
    database.execute("UPDATE workflow_worker_registrations SET last_heartbeat_at='2020-01-01 00:00:00.000000'").await;
    let attention = || async { dashboard(&app, "/api/system/operator-dashboard/bounded").await["needs_attention"].clone() };
    assert_eq!(attention().await["alerts"][0]["count"], 3);
    assert_eq!(request(&app, "DELETE", "/api/workers/signed-off", Value::Null).await.0, StatusCode::OK);
    database.execute("UPDATE workflow_worker_registrations SET status='superseded' WHERE worker_id='recovered'").await;
    let silent = attention().await;
    assert_eq!((&silent["total_alerts"], &silent["alerts"][0]["type"], &silent["alerts"][0]["count"]), (&json!(1), &json!("stuck_workers"), &json!(1)));
}

async fn start_of_type(app: &Router, workflow: &str, workflow_type: &str) {
    let (status, body) = request(app, "POST", "/api/workflows", json!({"workflow_id": workflow,
        "workflow_type": workflow_type, "task_queue": "test", "input": envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

// `workflowTypeDashboardSummary`: published PHP 2.11.1 narrows the run
// figures to the listed workflow types and echoes the list; the operator
// metrics keep the whole namespace.
#[tokio::test]
async fn workflow_type_dashboard_narrows_run_figures_like_php() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for workflow in ["first", "second"] {
        start(&app, workflow).await;
    }
    start_of_type(&app, "invoice", "billing").await;
    let path = "/api/system/operator-dashboard/bounded/workflow-types?workflow_types=";
    let echo = dashboard(&app, &format!("{path}%5B%22echo%22%5D")).await;
    assert_eq!(echo["flows"], 2);
    assert_eq!(echo["flows_past_hour"], 2);
    assert_eq!(echo["fleet_overview"]["current"], json!({"running":2,"failed":0}));
    assert_eq!(echo["workflow_type_health"].as_array().unwrap().len(), 1);
    assert_eq!(echo["workflow_type_health"][0]["workflow_type"], "echo");
    assert_eq!(echo["workflow_type_health"][0]["total_runs"], 2);
    assert_eq!(echo["workflow_scope"], json!({"namespace":"default","workflow_types":["echo"],"all_workflow_types":false}));
    assert_eq!(echo["operator_metrics_scope"], json!({"namespace":"default","workflow_types":null}));
    assert_eq!(echo["operator_metrics"]["history_audit_evaluation"], "not_requested");
    assert_eq!(echo["operator_metrics"]["runs"]["total"], 3, "the operator metrics keep the namespace");
    let billing = dashboard(&app, &format!("{path}%5B%22billing%22%2C%22missing%22%5D")).await;
    assert_eq!(billing["flows"], 1);
    assert_eq!(billing["max_wait_time_workflow"]["instance_id"], "invoice");
    assert_eq!(billing["workflow_type_health"][0]["workflow_type"], "billing");
    let none = dashboard(&app, &format!("{path}%5B%5D")).await;
    assert_eq!(none["flows"], 0);
    assert_eq!(none["max_wait_time_workflow"], Value::Null);
    assert_eq!(none["workflow_type_health"], json!([]));
    assert_eq!(none["fleet_overview"]["current"], json!({"running":0,"failed":0}));
    assert_eq!(none["workflow_scope"]["workflow_types"], json!([]));
    let repeated = dashboard(&app, &format!("{path}%5B%22echo%22%2C%22echo%22%5D")).await;
    assert_eq!(repeated["flows"], 2);
    assert_eq!(repeated["workflow_scope"]["workflow_types"], json!(["echo", "echo"]));
    // PHP's whereIn compares through the column: MySQL and MariaDB collations
    // ignore case, SQLite and PostgreSQL do not.
    let upper = dashboard(&app, &format!("{path}%5B%22ECHO%22%5D")).await;
    let folds_case = matches!(database, TestDatabase::MySql { .. });
    assert_eq!(upper["flows"], if folds_case { 2 } else { 0 });
    let all = dashboard(&app, "/api/system/operator-dashboard/bounded").await;
    assert_eq!(all["flows"], 3);
    assert_eq!(all["workflow_scope"]["all_workflow_types"], true);
}

#[tokio::test]
async fn workflow_type_dashboard_validates_its_list_like_php() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let path = "/api/system/operator-dashboard/bounded/workflow-types";
    for (query, message) in [
        ("", "The workflow types field is required."),
        ("?workflow_types=%7B%22a%22%3A%22b%22%7D", "Provide a JSON list of workflow types with at most 4096 encoded bytes."),
        ("?workflow_types=%5B%22%22%5D", "Workflow types must be nonempty strings of at most 255 characters."),
        ("?workflow_types=nope", "The workflow types field must be a valid JSON string."),
    ] {
        let (status, body) = request(&app, "GET", &format!("{path}{query}"), Value::Null).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}: {body}");
        assert_eq!(body["errors"]["workflow_types"], json!([message]), "{query}");
    }
}
