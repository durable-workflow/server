//! Server #1958: replays the Lean extended lease lifecycle scenarios
//! (`formal/vectors/lease-extended-v1.json`) over HTTP on every supported
//! database. Covers cooperative cancellation handshake vs cleanup deadline
//! sweep vs direct cancel, worker sessions lifecycle/fencing/orphaning, and
//! provisional delivery offers with sweep expiry.
use super::*;
use std::collections::HashMap;

const LONG_AGO: &str = "'2020-01-02 03:04:05.000000'";
const LEASE_TOKEN: &str = "lease_registration_token";
const DELIVERY: &str = "activity_delivery_release_v1";
const PROTOCOL: &str = "1.20";

#[derive(serde::Deserialize)]
struct Vectors {
    fixture_schema: String,
    scenarios: Vec<Scenario>,
}

#[derive(serde::Deserialize)]
struct Scenario {
    id: String,
    kind: String,
    #[serde(default)]
    abandon: bool,
    steps: Vec<Value>,
}

async fn replay_scenario(database: &TestDatabase, scenario: &Scenario) {
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let wf_id = format!("formal-lease-ext-{}", scenario.id);
    let queue = format!("fle-{}", scenario.id);
    let is_session_only = scenario.id == "worker-session-lifecycle-and-fencing";
    let uses_provisional = scenario
        .steps
        .iter()
        .any(|s| s["op"] == "offer_task" && s["provisional"] == true);

    let mut run_id = String::new();
    let mut setup_tok = String::new();
    let setup_worker = format!("setup-{}", scenario.id);
    if !is_session_only {
        let (st, reg) = request_protocol(
            &app,
            "POST",
            "/api/worker/register",
            json!({
                "worker_id": setup_worker,
                "task_queue": queue,
                "runtime": "rust",
                "supported_workflow_types": ["echo"],
                "supported_activity_types": [],
                "capabilities": [LEASE_TOKEN, "cooperative_cancellation"]
            }),
            PROTOCOL,
        )
        .await;
        assert!(st.is_success(), "{}: setup register: {reg}", scenario.id);
        setup_tok = reg["registration_token"].as_str().unwrap().to_owned();

        let (st, started) = request(
            &app,
            "POST",
            "/api/workflows",
            json!({
                "workflow_id": wf_id,
                "workflow_type": "echo",
                "task_queue": queue,
                "input": envelope(Payload::Null)
            }),
        )
        .await;
        assert!(st.is_success(), "{}: start: {started}", scenario.id);
        run_id = started["run_id"].as_str().unwrap().to_owned();

        let (st, polled) = request_protocol(
            &app,
            "POST",
            "/api/worker/workflow-tasks/poll",
            json!({
                "worker_id": setup_worker,
                "task_queue": queue,
                "timeout_seconds": 0,
                "registration_token": setup_tok
            }),
            PROTOCOL,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{}: setup poll: {polled}", scenario.id);
        let wf_task = polled["task"].clone();
        let policy = if scenario.abandon { "abandon" } else { "try_cancel" };
        let (st, done) = request_protocol(
            &app,
            "POST",
            &format!("/api/worker/workflow-tasks/{}/complete", wf_task["task_id"].as_str().unwrap()),
            json!({
                "lease_owner": setup_worker,
                "registration_token": setup_tok,
                "workflow_task_attempt": wf_task["workflow_task_attempt"],
                "commands": [{
                    "type": "schedule_activity",
                    "activity_type": "act",
                    "task_queue": queue,
                    "cancellation_policy": policy,
                    "schedule_to_close_timeout": 300,
                    "retry_policy": {"max_attempts": 10, "backoff_seconds": [0]},
                    "arguments": envelope(Payload::Array(vec![]))
                }]
            }),
            PROTOCOL,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{}: setup schedule activity: {done}", scenario.id);
    }

    let mut worker_tokens: HashMap<u64, String> = HashMap::new();
    let mut token_by_model_id: HashMap<u64, String> = HashMap::new();
    let mut deliveries: HashMap<u64, Value> = HashMap::new();
    let mut cancel_request_id: Option<Value> = None;
    let mut cancel_deadline: Option<chrono::DateTime<chrono::FixedOffset>> = None;
    let mut cancel_task: Option<Value> = None;
    let mut polls: u64 = 0;

    for (idx, step) in scenario.steps.iter().enumerate() {
        let op = step["op"].as_str().unwrap();
        let expect = step["expect"].as_str().unwrap();
        let ctx = format!("{} step {idx} ({op})", scenario.id);

        match op {
            "register_worker" => {
                let w = step["worker"].as_u64().unwrap();
                let max_s = step["max_sessions"].as_u64().unwrap();
                let mut caps = vec![json!(LEASE_TOKEN)];
                if uses_provisional {
                    caps.push(json!(DELIVERY));
                }
                let (st, body) = request_protocol(
                    &app,
                    "POST",
                    "/api/worker/register",
                    json!({
                        "worker_id": format!("w-{w}"),
                        "task_queue": queue,
                        "runtime": "rust",
                        "supported_workflow_types": [],
                        "supported_activity_types": ["act"],
                        "capabilities": caps,
                        "max_concurrent_worker_sessions": max_s
                    }),
                    PROTOCOL,
                )
                .await;
                assert!(st.is_success(), "{ctx}: {body}");
                let tok = body["registration_token"].as_str().unwrap().to_owned();
                worker_tokens.insert(w, tok.clone());
                token_by_model_id.insert(step["token"].as_u64().unwrap(), tok);
                assert_eq!(expect, "registered", "{ctx}");
            }
            "deregister_worker" => {
                let w = step["worker"].as_u64().unwrap();
                let tok = worker_tokens.remove(&w).unwrap_or_default();
                let (st, body) = request_protocol(
                    &app,
                    "POST",
                    &format!("/api/worker/registrations/w-{w}/deregister"),
                    json!({"registration_token": tok}),
                    PROTOCOL,
                )
                .await;
                assert_eq!(st, StatusCode::OK, "{ctx}: {body}");
                assert_eq!(expect, "accepted", "{ctx}");
            }
            "offer_task" => {
                let w = step["worker"].as_u64().unwrap();
                polls += 1;
                let tok = worker_tokens.get(&w).cloned().unwrap_or_default();
                let (st, body) = request_protocol(
                    &app,
                    "POST",
                    &format!("/api/worker/{}-tasks/poll", scenario.kind),
                    json!({
                        "worker_id": format!("w-{w}"),
                        "task_queue": queue,
                        "timeout_seconds": 0,
                        "poll_request_id": format!("fle-{}-{polls}", scenario.id),
                        "registration_token": tok
                    }),
                    PROTOCOL,
                )
                .await;
                assert_eq!(st, StatusCode::OK, "{ctx}: {body}");
                if expect == "delivered" {
                    assert!(body["task"].is_object(), "{ctx}: expected task: {body}");
                    let att = step["attempt"].as_u64().unwrap();
                    deliveries.insert(att, body["task"].clone());
                } else {
                    assert!(!body["task"].is_object(), "{ctx}: expected refusal: {body}");
                }
            }
            "admit_offer" | "release_offer" | "complete_task" => {
                let owner = step["owner"].as_u64().unwrap();
                let tok_id = step["token"].as_u64().unwrap();
                let att = step["attempt"].as_u64().unwrap();
                let tok = token_by_model_id.get(&tok_id).cloned().unwrap_or_default();
                let task = deliveries
                    .get(&att)
                    .or_else(|| deliveries.values().next())
                    .expect("delivered task");
                let route = match op {
                    "admit_offer" => "admit",
                    "release_offer" => "release",
                    _ => "complete",
                };
                let mut body = json!({
                    "lease_owner": format!("w-{owner}"),
                    "registration_token": tok,
                    "activity_attempt_id": task["activity_attempt_id"]
                });
                if route == "complete" {
                    body["result"] = envelope(Payload::Null);
                }
                let (st, answer) = request_protocol(
                    &app,
                    "POST",
                    &format!("/api/worker/activity-tasks/{}/{route}", task["task_id"].as_str().unwrap()),
                    body,
                    PROTOCOL,
                )
                .await;
                let ok = st.is_success() && answer["recorded"] != false;
                if expect == "accepted" {
                    assert!(ok, "{ctx}: expected accepted, got {st} {answer}");
                } else {
                    assert!(!ok, "{ctx}: expected refused, got {st} {answer}");
                }
            }
            "request_cancel" => {
                let model_timeout = step["cleanup_timeout"].as_u64().unwrap();
                // Keep short-deadline test scenarios fast while preserving ordering.
                let timeout = if model_timeout <= 10 { 1 } else { model_timeout };
                let (st, body) = request(
                    &app,
                    "POST",
                    &format!("/api/workflows/{wf_id}/request-cancellation"),
                    json!({"reason":"formal lease extended","cleanup_timeout_seconds": timeout}),
                )
                .await;
                assert_eq!(st, StatusCode::ACCEPTED, "{ctx}: {body}");
                cancel_request_id = Some(body["cancellation_request"]["request_id"].clone());
                cancel_deadline = body["cancellation_request"]["cleanup_deadline_at"]
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
                assert_eq!(expect, "accepted", "{ctx}");
            }
            "deliver_cancel" => {
                let (st, polled) = request_protocol(
                    &app,
                    "POST",
                    "/api/worker/workflow-tasks/poll",
                    json!({
                        "worker_id": setup_worker,
                        "task_queue": queue,
                        "timeout_seconds": 0,
                        "registration_token": setup_tok
                    }),
                    PROTOCOL,
                )
                .await;
                assert_eq!(st, StatusCode::OK, "{ctx}: {polled}");
                assert!(polled["task"].is_object(), "{ctx}: expected cancellation workflow task");
                let task = polled["task"].clone();
                let req_id = cancel_request_id.clone().expect("cancel request id");
                let (st, delivered) = request_protocol(
                    &app,
                    "POST",
                    &format!(
                        "/api/worker/workflow-tasks/{}/deliver-cancellation",
                        task["task_id"].as_str().unwrap()
                    ),
                    json!({
                        "lease_owner": task["lease_owner"],
                        "registration_token": setup_tok,
                        "workflow_task_attempt": task["workflow_task_attempt"],
                        "request_id": req_id,
                        "sequence": 1,
                        "call_kind": "activity"
                    }),
                    PROTOCOL,
                )
                .await;
                assert_eq!((st, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{ctx}: {delivered}");
                cancel_task = Some(task);
                assert_eq!(expect, "accepted", "{ctx}");
            }
            "close_cooperatively" => {
                if expect == "refused" {
                    assert!(cancel_task.is_none(), "{ctx}: cancel was never delivered");
                } else {
                    let task = cancel_task.take().expect("delivered cancel task");
                    let (st, body) = request_protocol(
                        &app,
                        "POST",
                        &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
                        json!({
                            "lease_owner": setup_worker,
                            "registration_token": setup_tok,
                            "workflow_task_attempt": task["workflow_task_attempt"],
                            "commands": [{"type":"complete_workflow","result":envelope(Payload::Null)}]
                        }),
                        PROTOCOL,
                    )
                    .await;
                    assert_eq!(st, StatusCode::OK, "{ctx}: {body}");
                }
            }
            "close_direct" => {
                let (st, body) = request(
                    &app,
                    "POST",
                    &format!("/api/workflows/{wf_id}/cancel"),
                    json!({"reason":"direct cancel"}),
                )
                .await;
                assert!(st.is_success(), "{ctx}: {body}");
                assert_eq!(expect, "accepted", "{ctx}");
            }
            "create_session" => {
                let w = step["worker"].as_u64().unwrap();
                let sid = step["session"].as_u64().unwrap();
                let lease = step["lease_seconds"].as_u64().unwrap();
                let ttl = step["ttl_seconds"].as_u64().unwrap();
                let (st, body) = request(
                    &app,
                    "POST",
                    "/api/worker/sessions",
                    json!({
                        "worker_id": format!("w-{w}"),
                        "session_id": format!("s-{sid}"),
                        "lease_seconds": lease,
                        "ttl_seconds": ttl
                    }),
                )
                .await;
                match expect {
                    "session_created" => assert_eq!((st, body["outcome"].as_str()), (StatusCode::CREATED, Some("created")), "{ctx}: {body}"),
                    "session_reused" => assert_eq!((st, body["outcome"].as_str()), (StatusCode::OK, Some("reused")), "{ctx}: {body}"),
                    "session_reacquired" => assert_eq!((st, body["outcome"].as_str()), (StatusCode::OK, Some("reacquired")), "{ctx}: {body}"),
                    "refused" => assert_eq!(st, StatusCode::CONFLICT, "{ctx}: {body}"),
                    other => panic!("{ctx}: unexpected session expect {other}"),
                }
            }
            "heartbeat_session" => {
                let w = step["worker"].as_u64().unwrap();
                let sid = step["session"].as_u64().unwrap();
                let lease = step["lease_seconds"].as_u64().unwrap();
                let (st, body) = request(
                    &app,
                    "POST",
                    &format!("/api/worker/sessions/s-{sid}/heartbeat"),
                    json!({"worker_id": format!("w-{w}"), "lease_seconds": lease}),
                )
                .await;
                if expect == "accepted" {
                    assert_eq!(st, StatusCode::OK, "{ctx}: {body}");
                } else {
                    assert!(!st.is_success(), "{ctx}: expected refusal, got {st} {body}");
                }
            }
            "close_session" => {
                let w = step["worker"].as_u64().unwrap();
                let sid = step["session"].as_u64().unwrap();
                let (st, body) = request(
                    &app,
                    "DELETE",
                    &format!("/api/worker/sessions/s-{sid}?worker_id=w-{w}"),
                    Value::Null,
                )
                .await;
                match expect {
                    "session_closed" => assert_eq!((st, body["outcome"].as_str()), (StatusCode::OK, Some("closed")), "{ctx}: {body}"),
                    "session_already_closed" => assert_eq!((st, body["outcome"].as_str()), (StatusCode::OK, Some("already_closed")), "{ctx}: {body}"),
                    "refused" => assert!(!st.is_success(), "{ctx}: {body}"),
                    other => panic!("{ctx}: unexpected close_session expect {other}"),
                }
            }
            "advance" => {
                // Backdate leases and short-lease sessions; wait out short 1s cleanup deadlines.
                if !run_id.is_empty() {
                    database
                        .execute(sqlx::AssertSqlSafe(format!(
                            "UPDATE workflow_tasks SET lease_expires_at={LONG_AGO} WHERE workflow_run_id='{run_id}' AND lease_expires_at IS NOT NULL"
                        )))
                        .await;
                }
                if let Some(deadline) = cancel_deadline {
                    while chrono::Utc::now() <= deadline {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
                database
                    .execute(sqlx::AssertSqlSafe(format!(
                        "UPDATE workflow_worker_sessions SET lease_expires_at={LONG_AGO} WHERE lease_seconds <= 10 AND status='active'"
                    )))
                    .await;
            }
            "sweep" => {
                let (st, body) = request(
                    &app,
                    "POST",
                    "/api/system/repair/pass",
                    json!({"respect_throttle": false, "queue": queue}),
                )
                .await;
                assert!(st.is_success(), "{ctx}: {body}");
            }
            other => panic!("{ctx}: unknown extended lease op {other}"),
        }
    }

    runtime.close().await;
}

#[tokio::test]
async fn extended_lease_lifecycle_vectors_hold_on_server() {
    let vectors: Vectors =
        serde_json::from_str(include_str!("../../formal/vectors/lease-extended-v1.json")).unwrap();
    assert_eq!(vectors.fixture_schema, "durable-workflow.formal-lease-extended/v1");
    assert!(!vectors.scenarios.is_empty());

    let database = TestDatabase::new().await;
    for scenario in &vectors.scenarios {
        replay_scenario(&database, scenario).await;
    }
    database.remove().await;
}
