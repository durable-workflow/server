//! SQLite proof of the retained identity needed for a Native command link.
//! The fixture supplies synthetic trace parents. Native's routes, storage
//! schema and worker protocol are ordinary production paths throughout.

use super::*;
use chrono::{DateTime, Utc};
use sqlx::{Connection, Row, SqliteConnection, sqlite::SqliteConnectOptions};
use std::collections::BTreeMap;

const WORKER: &str = "command-link-worker";
const WORKFLOW: &str = "linked-commands";
const QUEUE: &str = "test";
const OTHER_QUEUE: &str = "unrelated-commands";
const FIRST_PARENT: &str = "00-11111111111111111111111111111111-1111111111111111-01";
const SECOND_PARENT: &str = "00-22222222222222222222222222222222-2222222222222222-01";
const UPDATE_PARENT: &str = "00-33333333333333333333333333333333-3333333333333333-01";

const LIVE_CLAIM: &str = "SELECT t.payload,r.workflow_instance_id,t.lease_expires_at
    FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id AND r.namespace=t.namespace
    WHERE t.namespace=?1 AND t.id=?2 AND t.workflow_run_id=?3 AND t.lease_owner=?4
        AND t.attempt_count=?5 AND t.status='leased' AND t.task_type='workflow'
        AND EXISTS (SELECT 1 FROM dw_worker_registration_incarnations w
            WHERE w.namespace=t.namespace AND w.worker_id=t.lease_owner AND w.token=?6 AND w.status='active')";

const SIGNAL_COMMAND: &str = "SELECT c.id FROM workflow_signal_records s JOIN workflow_commands c
    ON c.id=s.workflow_command_id AND c.workflow_instance_id=s.workflow_instance_id
        AND c.workflow_run_id=s.workflow_run_id
    WHERE s.id=?1 AND s.workflow_run_id=?2 AND s.workflow_instance_id=?3 AND c.id=?4
        AND c.resolved_workflow_run_id=s.workflow_run_id AND s.resolved_workflow_run_id=s.workflow_run_id
        AND c.command_type='signal' AND c.status='accepted' AND c.accepted_at IS NOT NULL AND c.rejected_at IS NULL
        AND s.status='received' AND s.closed_at IS NULL";

const UPDATE_COMMAND: &str = "SELECT c.id FROM workflow_updates u JOIN workflow_commands c
    ON c.id=u.workflow_command_id AND c.workflow_instance_id=u.workflow_instance_id
        AND c.workflow_run_id=u.workflow_run_id
    WHERE u.id=?1 AND u.workflow_run_id=?2 AND u.workflow_instance_id=?3 AND c.id=?4
        AND c.resolved_workflow_run_id=u.workflow_run_id AND u.resolved_workflow_run_id=u.workflow_run_id
        AND c.command_type='update' AND c.status='accepted' AND c.accepted_at IS NOT NULL AND c.rejected_at IS NULL
        AND u.status='accepted' AND u.closed_at IS NULL";

/// Resolve one command from the retained applying task under a single read
/// snapshot. In particular, history visibility does not grant a link to an
/// unrelated command on the same run.
/// The fixture relies on registration replacement atomically releasing the old
/// lease. Production projection must bind to the actual fenced grant.
async fn command_link(
    connection: &mut SqliteConnection,
    answer: &Value,
    token: &str,
    parents: &BTreeMap<String, &'static str>,
) -> Option<Value> {
    let task = &answer["task"];
    if answer["poll_status"] != "leased" || task["task_kind"] != "workflow" {
        return None;
    }
    let task_id = task["task_id"].as_str()?;
    let run_id = task["run_id"].as_str()?;
    let owner = task["lease_owner"].as_str()?;
    let attempt = task["workflow_task_attempt"].as_i64()?;
    let expiry = DateTime::parse_from_rfc3339(task["lease_expires_at"].as_str()?).ok()?.to_utc();
    let mut snapshot = connection.begin().await.unwrap();
    let row = sqlx::query(LIVE_CLAIM)
        .bind("default").bind(task_id).bind(run_id).bind(owner).bind(attempt).bind(token)
        .fetch_optional(&mut *snapshot).await.unwrap()?;
    if row.get::<Option<DateTime<Utc>>, _>("lease_expires_at") != Some(expiry) || expiry <= Utc::now() {
        return None;
    }
    let task_payload: Value = serde_json::from_str(row.get("payload")).unwrap();
    if task["resume_source_kind"] != task_payload["resume_source_kind"] {
        return None;
    }
    let (identity, query) = match task_payload["resume_source_kind"].as_str()? {
        "workflow_signal" => ("workflow_signal_id", SIGNAL_COMMAND),
        "workflow_update" => ("workflow_update_id", UPDATE_COMMAND),
        _ => return None,
    };
    if task[identity] != task_payload[identity] || task["workflow_command_id"] != task_payload["workflow_command_id"] {
        return None;
    }
    let command: String = sqlx::query_scalar(query)
        .bind(task_payload[identity].as_str()?).bind(run_id)
        .bind(row.get::<&str, _>("workflow_instance_id")).bind(task_payload["workflow_command_id"].as_str()?)
        .fetch_optional(&mut *snapshot).await.unwrap()?;
    let parent = parents.get(&command)?;
    Some(json!({"schema":"durable-workflow.trace-links","version":1,"task_id":task_id,"run_id":run_id,
        "namespace":"default","links":[{"kind":"command","command_id":command,
            "context":{"schema":"durable-workflow.trace-context","version":1,"carrier":{"traceparent":parent}}}]}))
}

async fn register(app: &Router, queue: &str) -> String {
    let parameters = json!([{"name":"value","type":"int","required":true,"variadic":false,
        "default_available":false,"allows_null":false}]);
    let (status, answer) = request(app, "POST", "/api/worker/register", json!({
        "worker_id":WORKER,"task_queue":queue,"runtime":"php","supported_workflow_types":["echo"],
        "capabilities":["workflow_updates"],"workflow_command_contracts":{"echo":{
            "signals":["finish"],"signal_contracts":[{"name":"finish","parameters":parameters}],
            "updates":["set"],"update_validators":[],"update_contracts":[{"name":"set","parameters":parameters}]
        }}
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    answer["registration_token"].as_str().unwrap().to_owned()
}

async fn poll_queue(app: &Router, queue: &str, poll_id: &str, token: &str) -> (StatusCode, Value) {
    request(app, "POST", "/api/worker/workflow-tasks/poll", json!({
        "worker_id":WORKER,"task_queue":queue,"timeout_seconds":0,"poll_request_id":poll_id,
        "registration_token":token
    })).await
}

async fn claim(app: &Router, poll_id: &str, token: &str) -> Value {
    let (status, answer) = poll_queue(app, QUEUE, poll_id, token).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["poll_status"], "leased", "{answer}");
    assert!(answer["task"].get("observability_links").is_none());
    answer
}

async fn finish(app: &Router, answer: &Value, commands: Value) {
    let (status, body) = finish_task(app, &answer["task"], commands).await;
    assert_eq!(status, StatusCode::OK, "{}", body["message"]);
    assert_eq!(body["recorded"], true);
}

async fn signal(app: &Router, request_id: &str, value: i64) -> Value {
    let (status, answer) = request(app, "POST", &format!("/api/workflows/{WORKFLOW}/signal/finish"),
        json!({"request_id":request_id,"input":envelope(Payload::Array(vec![Payload::Long(value)]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    answer
}

fn check_link(link: &Value, answer: &Value, admitted: &Value, traceparent: &str) {
    assert_eq!(link["task_id"], answer["task"]["task_id"]);
    assert_eq!(link["run_id"], admitted["run_id"]);
    assert_eq!(link["links"], json!([{"kind":"command","command_id":admitted["command_id"],
        "context":{"schema":"durable-workflow.trace-context","version":1,"carrier":{"traceparent":traceparent}}}]));
}

#[tokio::test]
async fn command_links_follow_only_the_retained_applying_claim() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("command-links.sqlite");
    let runtime = Runtime::open_with_worker_lease_credential(path.to_str().unwrap(), "test-token".into(), WorkerLeaseCredential::Declared).await.unwrap();
    let app = router(runtime.clone());
    let mut connection = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(path).read_only(true)).await.unwrap();
    let original_token = register(&app, QUEUE).await;

    let (status, run) = request(&app, "POST", "/api/workflows", json!({
        "workflow_id":WORKFLOW,"workflow_type":"echo","task_queue":QUEUE,"input":envelope(Payload::Array(vec![]))
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{run}");
    let opening = claim(&app, "opening", &original_token).await;
    assert!(command_link(&mut connection, &opening, &original_token, &BTreeMap::new()).await.is_none());
    finish(&app, &opening, json!([
        {"type":"open_signal_wait","signal_name":"finish"},
        {"type":"open_signal_wait","signal_name":"finish"},
    ])).await;

    let first = signal(&app, "signal-one", 1).await;
    let retry = signal(&app, "signal-one", 1).await;
    assert_eq!(first["command_id"], retry["command_id"]);
    let second = signal(&app, "signal-two", 2).await;
    let (status, update) = request(&app, "POST", &format!("/api/workflows/{WORKFLOW}/update/set"),
        json!({"request_id":"update-three","input":envelope(Payload::Array(vec![Payload::Long(3)])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    let parents: BTreeMap<_, _> = [(&first, FIRST_PARENT), (&second, SECOND_PARENT), (&update, UPDATE_PARENT)]
        .into_iter().map(|(admitted, parent)| (admitted["command_id"].as_str().unwrap().to_owned(), parent)).collect();
    assert_eq!(parents.len(), 3);

    let original = claim(&app, "first-signal", &original_token).await;
    let visible = original["task"]["history_events"].to_string();
    assert!(visible.contains(second["command_id"].as_str().unwrap()));
    assert!(visible.contains(update["command_id"].as_str().unwrap()));
    let first_link = command_link(&mut connection, &original, &original_token, &parents).await.unwrap();
    check_link(&first_link, &original, &first, FIRST_PARENT);
    let replay = claim(&app, "first-signal", &original_token).await;
    assert_eq!(command_link(&mut connection, &replay, &original_token, &parents).await, Some(first_link));
    let mut mismatched = original.clone();
    mismatched["task"]["workflow_command_id"] = second["command_id"].clone();
    assert!(command_link(&mut connection, &mismatched, &original_token, &parents).await.is_none());

    let moved_token = register(&app, OTHER_QUEUE).await;
    assert!(command_link(&mut connection, &original, &original_token, &parents).await.is_none());
    assert!(command_link(&mut connection, &original, &moved_token, &parents).await.is_none());
    let (status, other) = poll_queue(&app, OTHER_QUEUE, "different-queue", &moved_token).await;
    assert_eq!(status, StatusCode::OK, "{other}");
    assert_eq!(other["poll_status"], "empty", "{other}");

    let replacement_token = register(&app, QUEUE).await;
    assert!(command_link(&mut connection, &original, &replacement_token, &parents).await.is_none());
    let replacement = claim(&app, "first-signal-replacement", &replacement_token).await;
    assert_eq!(replacement["task"]["task_id"], original["task"]["task_id"]);
    assert_eq!(replacement["task"]["workflow_task_attempt"], 2);
    assert!(command_link(&mut connection, &replacement, &original_token, &parents).await.is_none());
    assert!(command_link(&mut connection, &replacement, &moved_token, &parents).await.is_none());
    let link = command_link(&mut connection, &replacement, &replacement_token, &parents).await.unwrap();
    check_link(&link, &replacement, &first, FIRST_PARENT);
    finish(&app, &replacement, json!([{"type":"start_timer","delay_seconds":600}])).await;

    let second_claim = claim(&app, "second-signal", &replacement_token).await;
    let link = command_link(&mut connection, &second_claim, &replacement_token, &parents).await.unwrap();
    check_link(&link, &second_claim, &second, SECOND_PARENT);
    finish(&app, &second_claim, json!([{"type":"start_timer","delay_seconds":600}])).await;

    let update_claim = claim(&app, "applying-update", &replacement_token).await;
    assert_eq!(update_claim["task"]["workflow_update_id"], update["update_id"]);
    let link = command_link(&mut connection, &update_claim, &replacement_token, &parents).await.unwrap();
    check_link(&link, &update_claim, &update, UPDATE_PARENT);
    finish(&app, &update_claim,
        json!([{"type":"complete_update","update_id":update["update_id"],"result":envelope(Payload::Long(3))}])).await;
    assert!(command_link(&mut connection, &update_claim, &replacement_token, &parents).await.is_none());

    let run_id = run["run_id"].as_str().unwrap();
    for (kind, admitted, claim) in [("SignalApplied", &first, &replacement),
        ("SignalApplied", &second, &second_claim), ("UpdateApplied", &update, &update_claim)] {
        let command_id = admitted["command_id"].as_str().unwrap();
        let applying_tasks: Vec<String> = sqlx::query_scalar(
            "SELECT workflow_task_id FROM workflow_history_events
             WHERE workflow_run_id=?1 AND event_type=?2 AND workflow_command_id=?3",
        )
        .bind(run_id)
        .bind(kind)
        .bind(command_id)
        .fetch_all(&mut connection)
        .await
        .unwrap();
        assert_eq!(applying_tasks, [claim["task"]["task_id"].as_str().unwrap()], "{kind} for {command_id}");
    }
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(!history.to_string().contains("observability_links"));
    connection.close().await.unwrap();
    runtime.close().await;
}
