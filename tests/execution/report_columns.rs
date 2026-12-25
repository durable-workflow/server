//! Server #2210: an error report always arrives, and the history keeps it as it
//! was sent. Only its columns get a text that fits. The limits are those of the
//! published MySQL schema, so a new column that gets a report's text uncut fails
//! here on every database, not only on MySQL. A NUL fails on PostgreSQL.
use super::update_validation::{poll_validation, send_update, update_body};
use super::*;

const READER: &str = "activity_failure_cause_chain_reader";

/// Every column of the schema with a limit: its table, its name, the most it
/// holds, and whether that counts bytes.
fn limited_columns() -> Vec<(String, Vec<(String, bool)>, Vec<i64>)> {
    let mut tables: Vec<(String, Vec<(String, bool)>, Vec<i64>)> = Vec::new();
    for line in include_str!("../../migrations/mysql/schema.sql").lines() {
        if let Some(name) = line.strip_prefix("CREATE TABLE IF NOT EXISTS `") {
            tables.push((name.split('`').next().unwrap().into(), vec![], vec![]));
        } else if let Some((column, kind)) = line.strip_prefix("  `").and_then(|line| line.split_once("` ")) {
            let table = tables.last_mut().unwrap();
            if let Some(most) = kind.strip_prefix("varchar(") {
                table.1.push((column.into(), false));
                table.2.push(most.split(')').next().unwrap().parse().unwrap());
            } else if kind.starts_with("text") {
                table.1.push((column.into(), true));
                table.2.push(65_535);
            }
        }
    }
    tables.retain(|table| !table.1.is_empty());
    let known = |table: &str, column: &str| tables.iter().any(|entry| entry.0 == table && entry.1.iter().any(|(name, _)| name == column));
    assert!(known("workflow_failures", "message") && known("workflow_failures", "exception_class") && known("workflow_tasks", "last_error"));
    tables
}

async fn worker(app: &Router) {
    let parameters = json!([{"name":"value","type":"int","required":true,"variadic":false,"default_available":false,"allows_null":false}]);
    let (status, body) = request(app, "POST", "/api/worker/register", json!({
        "worker_id":"reporter","task_queue":"test","runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":["act"],
        "capabilities":["workflow_updates","update_validation_tasks","local_activities","query_tasks",READER],
        "capability_manifest":{"local_activities":{"supported":true,"minimum_protocol_version":"1.0"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.0"},"sticky_execution":{"supported":false,"minimum_protocol_version":"1.0"}},
        "workflow_command_contracts":{"echo":{"signals":["finish"],"signal_contracts":[{"name":"finish","parameters":parameters}],
            "queries":["state"],"query_contracts":[{"name":"state","parameters":[]}],
            "updates":["set","check"],"update_validators":["check"],
            "update_contracts":[{"name":"set","parameters":parameters},{"name":"check","parameters":parameters}]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

fn arrived(what: &str, answer: (StatusCode, Value)) -> Value {
    assert_eq!(answer.0, StatusCode::OK, "{what}: {}", answer.1);
    answer.1
}

/// Reports an error in every way there is, with `message` and `kind` in every
/// text field.
async fn report_everywhere(app: &Router, database: &TestDatabase, id: &str, message: &str, kind: &str, causes: &Value) -> Value {
    let mut failure = json!({"message":message,"type":kind,"class":kind,"stack_trace":message,"details":{"type":kind,"note":message}});
    if !causes.is_null() {
        failure["causes"] = causes.clone();
    }
    let started = start(app, id).await;
    let fail_turn = |turn: &Value| (format!("/api/worker/workflow-tasks/{}/fail", turn["task_id"].as_str().unwrap()),
        json!({"lease_owner":"reporter","workflow_task_attempt":turn["workflow_task_attempt"],
            "failure":{"message":message,"type":kind,"reason":kind,"stack_trace":message}}));
    let (path, body) = fail_turn(&poll(app, "reporter", "workflow").await);
    arrived("workflow task", request(app, "POST", &path, body).await);
    database.execute("UPDATE workflow_tasks SET available_at='2020-01-01 00:00:00' WHERE status='ready'").await;

    let turn = poll(app, "reporter", "workflow").await;
    arrived("schedule", finish_task(app, &turn, json!([
        {"type":"record_local_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![])),"outcome":"failed","message":message,
            "exception_type":kind,"attempts":[{"attempt_id":format!("{id}-1"),"attempt_number":1,"outcome":"failed","duration_ms":5,
                "message":message,"exception_type":kind}]},
        {"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![])),"retry_policy":{"max_attempts":1}},
    ])).await);
    let task = poll(app, "reporter", "activity").await;
    let path = format!("/api/worker/activity-tasks/{}", task["task_id"].as_str().unwrap());
    let owned = |fields: Value| {
        let mut body = json!({"activity_attempt_id":task["activity_attempt_id"],"lease_owner":"reporter"});
        body.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        body
    };
    arrived("heartbeat", request(app, "POST", &format!("{path}/heartbeat"), owned(json!({"message":message,"details":{"note":message}}))).await);
    arrived("activity", request(app, "POST", &format!("{path}/fail"), owned(json!({"failure":failure}))).await);

    let turn = poll(app, "reporter", "workflow").await;
    arrived("child", finish_task(app, &turn, json!([{"type":"start_child_workflow","workflow_type":"echo","arguments":envelope(Payload::Array(vec![]))}])).await);
    let ending = json!([{"type":"fail_workflow","message":message,"exception_type":kind,"exception_class":kind,
        "exception":{"message":message,"type":kind,"class":kind}}]);
    let child = poll(app, "reporter", "workflow").await;
    assert_ne!(child["workflow_id"], json!(id), "{id}");
    arrived("failed child", finish_task(app, &child, ending.clone()).await);

    let turn = poll(app, "reporter", "workflow").await;
    assert_eq!(turn["workflow_id"], json!(id), "{id}");
    arrived("wait", finish_task(app, &turn, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await);
    let (status, accepted) = request(app, "POST", &format!("/api/workflows/{id}/update/set"),
        json!({"input":envelope(Payload::Array(vec![Payload::Long(5)])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let turn = poll(app, "reporter", "workflow").await;
    arrived("update", finish_task(app, &turn, json!([{"type":"fail_update","update_id":accepted["update_id"],"message":message,
        "exception_type":kind,"exception_class":kind}])).await);

    let pending = send_update(app, id, "check", update_body(9, Some("checked")));
    let task = poll_validation(app, "reporter", "test").await;
    arrived("validation", request(app, "POST", &format!("/api/worker/update-validation-tasks/{}/reject", task["update_validation_task_id"].as_str().unwrap()),
        json!({"lease_owner":"reporter","update_validation_attempt":task["update_validation_attempt"],
            "failure":{"message":message,"reason":kind,"type":kind,"validation_errors":{"value":[message]}}})).await);
    let (status, rejected) = pending.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{rejected}");

    let (status, body) = request(app, "POST", &format!("/api/workflows/{id}/signal/finish"),
        json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let turn = poll(app, "reporter", "workflow").await;
    let ended = arrived("workflow", finish_task(app, &turn, ending).await);
    assert_eq!(ended["run_status"], "failed", "{ended}");
    run_history(app, &started["workflow_id"], &started["run_id"]).await
}

#[tokio::test]
async fn an_error_report_arrives_as_it_was_sent() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_activity_failure_causes(true);
    let app = router(runtime.clone());
    worker(&app).await;
    let plain = json!([{"type":"Cause","message":"m"}]);
    let nuls = json!([{"type":format!("{}T", "\0".repeat(127)),"message":format!("{}m", "\0".repeat(2_047))}]);
    for (id, message, kind, causes) in [
        ("nul", "\0".repeat(70_000), "\0".repeat(300), &nuls),
        ("short", "a\0b\\u0000\\\0".to_owned(), "T\0".to_owned(), &Value::Null),
        ("mixed", "\0界🦀".repeat(10_000), "\0界🦀".repeat(100), &nuls),
        ("four-bytes", "🦀".repeat(20_000), "🦀".repeat(300), &plain),
        ("plain", "a".repeat(71_100), "a".repeat(300), &plain),
    ] {
        let history = report_everywhere(&app, &database, id, &message, &kind, causes).await;
        summaries_settled(&database).await;
        for (table, columns, most) in limited_columns() {
            for ((column, longest), most) in columns.iter().zip(database.longest(&table, &columns).await).zip(most) {
                assert!(longest <= most, "{id}: {table}.{} has {longest} of {most}", column.0);
            }
        }
        let events = history.as_array().unwrap();
        let reported: Vec<_> = events.iter().filter(|event| matches!(event["event_type"].as_str().unwrap(), "ActivityFailed" | "ChildRunFailed" | "UpdateCompleted" | "WorkflowFailed"))
            .map(|event| &event["payload"]).collect();
        assert_eq!(reported.len(), 5, "{id}");
        for payload in reported {
            assert!(payload["message"] == json!(message) && payload["exception_type"] == json!(kind), "{id}: {}", payload["message"].to_string().len());
        }
        let (status, body) = request(&app, "GET", &format!("/api/workflows/{id}"), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{id}: {body}");
    }
    runtime.close().await;
    database.remove().await;
}

// A worker that didn't get the answer sends its report or its poll again.
#[tokio::test]
async fn a_repeated_report_with_a_nul_is_recognized() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    start(&app, "repeated").await;
    let turn = poll(&app, "reporter", "workflow").await;
    arrived("schedule", finish_task(&app, &turn, json!([{"type":"schedule_activity","activity_type":"act",
        "arguments":envelope(Payload::Array(vec![])),"retry_policy":{"max_attempts":1}}])).await);
    let task = poll(&app, "reporter", "activity").await;
    let path = format!("/api/worker/activity-tasks/{}/fail", task["task_id"].as_str().unwrap());
    let report = json!({"activity_attempt_id":task["activity_attempt_id"],"lease_owner":"reporter","failure":{"message":"a\0b\\u0000","type":"T\0"}});
    assert_eq!(arrived("report", request(&app, "POST", &path, report.clone()).await)["recorded"], true);
    let (status, again) = request(&app, "POST", &path, report).await;
    assert_eq!((status, &again["reason"], &again["recorded"]), (StatusCode::CONFLICT, &json!("stale_attempt"), &json!(false)), "{again}");
    // The history in this answer has the NUL, and so has the kept answer.
    let ask = json!({"worker_id":"reporter","task_queue":"test","timeout_seconds":0,"poll_request_id":"once"});
    let first = arrived("poll", request(&app, "POST", "/api/worker/workflow-tasks/poll", ask.clone()).await);
    assert!(first["task"]["history_events"].to_string().contains("a\\u0000b\\\\u0000"), "{first}");
    let second = arrived("poll again", request(&app, "POST", "/api/worker/workflow-tasks/poll", ask).await);
    assert_eq!(first["task"], second["task"]);
    runtime.close().await;
    database.remove().await;
}
