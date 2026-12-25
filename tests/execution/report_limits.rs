//! Server #2210: an error report always arrives, however long its texts are. The
//! limits are those of the published MySQL schema, so a new column that gets a
//! report's text uncut fails here on every database, not only on MySQL.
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
        "capability_manifest":{"local_activities":{"supported":true,"minimum_protocol_version":"1.0"}},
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
    let failure = json!({"message":message,"type":kind,"class":kind,"stack_trace":message,"details":{"type":kind,"note":message},"causes":causes});
    let started = start(app, id).await;
    let fail_turn = |turn: &Value| (format!("/api/worker/workflow-tasks/{}/fail", turn["task_id"].as_str().unwrap()),
        json!({"lease_owner":"reporter","workflow_task_attempt":turn["workflow_task_attempt"],
            "failure":{"message":message,"type":kind,"reason":kind,"stack_trace":message}}));
    let (path, body) = fail_turn(&poll(app, "reporter", "workflow").await);
    arrived("workflow task", request(app, "POST", &path, body).await);
    database.execute("UPDATE workflow_tasks SET available_at='2020-01-01 00:00:00' WHERE status='ready'").await;

    // The activity's policy names the whole type, so the first error is its last.
    let turn = poll(app, "reporter", "workflow").await;
    arrived("schedule", finish_task(app, &turn, json!([
        {"type":"record_local_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![])),"outcome":"failed","message":message,
            "exception_type":kind,"attempts":[{"attempt_id":format!("{id}-1"),"attempt_number":1,"outcome":"failed","duration_ms":5,
                "message":message,"exception_type":kind}]},
        {"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![])),
            "retry_policy":{"max_attempts":5,"backoff_seconds":[0],"non_retryable_error_types":[if kind.contains('\0') { "Other" } else { kind }]}},
    ])).await);
    let task = poll(app, "reporter", "activity").await;
    let path = format!("/api/worker/activity-tasks/{}", task["task_id"].as_str().unwrap());
    let owned = |fields: Value| {
        let mut body = json!({"activity_attempt_id":task["activity_attempt_id"],"lease_owner":"reporter"});
        body.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        body
    };
    arrived("heartbeat", request(app, "POST", &format!("{path}/heartbeat"), owned(json!({"message":message,"details":{"note":message}}))).await);
    let mut last = failure.clone();
    if kind.contains('\0') {
        last["non_retryable"] = json!(true);
    }
    arrived("activity", request(app, "POST", &format!("{path}/fail"), owned(json!({"failure":last}))).await);

    let turn = poll(app, "reporter", "workflow").await;
    arrived("wait", finish_task(app, &turn, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await);
    let (status, accepted) = request(app, "POST", &format!("/api/workflows/{id}/update/set"),
        json!({"input":envelope(Payload::Array(vec![Payload::Long(5)])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let turn = poll(app, "reporter", "workflow").await;
    arrived("update", finish_task(app, &turn, json!([{"type":"fail_update","update_id":accepted["update_id"],"message":message,
        "exception_type":kind,"exception_class":kind}])).await);

    let pending = send_update(app, id, "check", update_body(9, None));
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
    let ended = arrived("workflow", finish_task(app, &turn, json!([{"type":"fail_workflow","message":message,"exception_type":kind,"exception_class":kind,
        "exception":{"message":message,"type":kind,"class":kind}}])).await);
    assert_eq!(ended["run_status"], "failed", "{ended}");
    run_history(app, &started["workflow_id"], &started["run_id"]).await
}

#[tokio::test]
async fn an_error_report_of_any_length_arrives() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_activity_failure_causes(true);
    let app = router(runtime.clone());
    worker(&app).await;
    let plain = json!([{"type":"Cause","message":"m"}]);
    // What an SDK may send for a cause, and what each NUL makes of it.
    let nuls = json!([{"type":"\0".repeat(128),"message":"\0".repeat(2_048)}]);
    for (id, message, kind, causes) in [
        ("nul", "\0".repeat(62 * 1024), "\0".repeat(255), &nuls),
        ("mixed", "\0界🦀".repeat(7_900), "\0界🦀".repeat(85), &nuls),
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
        let retried = events.iter().filter(|event| event["event_type"] == "ActivityRetryScheduled").count();
        let failed: Vec<_> = events.iter().filter(|event| event["event_type"] == "ActivityFailed").map(|event| &event["payload"]).collect();
        assert_eq!((retried, failed.len()), (0, 2), "{id}");
        for payload in failed {
            for (field, most) in [("message", 62 * 1024), ("exception_type", 255)] {
                let text = payload[field].as_str().unwrap();
                assert!(text.ends_with(" [truncated]") && text.len() <= most && text.len() > most - 4, "{id}: {field} has {}", text.len());
            }
        }
        // Details and the stack trace are in the history without a limit.
        assert!(!history.to_string().contains("\\u0000"), "{id}");
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_error_report_that_fits_stays_as_it_is() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let (message, kind) = ("界".repeat(62 * 1024 / 3), "界".repeat(255));
    let history = report_everywhere(&app, &database, "fits", &message, &kind, &Value::Null).await;
    let texts = history.to_string();
    assert!(!texts.contains("[truncated]") && texts.contains(&message), "{} bytes", texts.len());
    runtime.close().await;
    database.remove().await;
}
