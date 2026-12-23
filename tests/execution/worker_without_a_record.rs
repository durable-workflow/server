//! Server #2144. A worker whose record is gone, for example because the Server
//! started with an empty database, hears `worker_not_registered` on every
//! route: nobody else holds its ID, so it can register again. A worker whose ID
//! was registered by another process never hears that.
use super::*;
use std::time::Duration;

const NOT_REGISTERED: &str = "worker_not_registered";

/// A worker request at the protocol that cancellation scopes need.
async fn worker_call(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/{path}"), body, "1.20").await
}

async fn register_worker(app: &Router, worker: &str, capabilities: Value) -> String {
    let unsupported = json!({"supported":false,"minimum_protocol_version":"1.18","reason":"raw_http"});
    let (status, body) = worker_call(app, "register", json!({"worker_id":worker,"task_queue":worker,"runtime":"php",
        "capability_manifest":{"local_activities":unsupported,"worker_sessions":unsupported,"sticky_execution":unsupported},
        "supported_workflow_types":["echo"],"supported_activity_types":["act"],"capabilities":capabilities,
        "workflow_command_contracts":{"echo":{"queries":["state"],"query_contracts":[{"name":"state","parameters":[]}]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["registration_token"].as_str().unwrap().to_owned()
}

/// The record goes first: a record without its token looks like a replacement
/// to a poll that looks between the two.
async fn forget(database: &TestDatabase, worker: &str) {
    for table in ["workflow_worker_registrations", "dw_worker_registration_incarnations"] {
        database.execute(sqlx::AssertSqlSafe(format!("DELETE FROM {table} WHERE worker_id='{worker}'"))).await;
    }
}

async fn start_on(app: &Router, queue: &str, workflow: &str) -> Value {
    let (status, body) = request(app, "POST", "/api/workflows", json!({"workflow_id":workflow,"workflow_type":"echo","task_queue":queue,
        "input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

async fn lease(app: &Router, worker: &str, kind: &str, token: &str) -> Value {
    let (status, body) = worker_call(app, &format!("{kind}-tasks/poll"),
        json!({"worker_id":worker,"task_queue":worker,"timeout_seconds":4,"registration_token":token})).await;
    assert_eq!((status, &body["poll_status"]), (StatusCode::OK, &json!("leased")), "{kind}: {body}");
    body["task"].clone()
}

/// What a route said about the registration, in `reason` or `poll_status`.
fn said(body: &Value) -> String {
    body["reason"].as_str().or(body["poll_status"].as_str()).unwrap_or_default().to_owned()
}

/// The answers of the routes that read or change a worker's registration.
async fn worker_routes(app: &Router, worker: &str, token: &str) -> Vec<(String, String)> {
    let mut answers = Vec::new();
    for kind in ["workflow", "activity", "query", "update-validation"] {
        for id in [Value::Null, json!(format!("{worker}-{kind}"))] {
            let mut body = json!({"worker_id":worker,"task_queue":worker,"timeout_seconds":0,"registration_token":token});
            if !id.is_null() {
                body["poll_request_id"] = id;
            }
            let (_, answer) = worker_call(app, &format!("{kind}-tasks/poll"), body).await;
            answers.push((format!("{kind} poll"), said(&answer)));
        }
    }
    for (route, body) in [
        ("heartbeat", json!({"worker_id":worker,"registration_token":token})),
        ("sessions", json!({"worker_id":worker,"task_queue":worker,"session_id":"kept","registration_token":token})),
        ("sessions/kept/heartbeat", json!({"worker_id":worker,"registration_token":token})),
    ] {
        let (_, answer) = worker_call(app, route, body).await;
        answers.push((route.into(), said(&answer)));
    }
    answers
}

/// The answers of the routes on tasks the worker holds.
async fn task_routes(app: &Router, workflow: &Value, query: &Value, token: Option<&str>) -> Vec<(String, String)> {
    let mut answers = Vec::new();
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    let workflow_path = format!("workflow-tasks/{}", text(&workflow["task_id"]));
    let query_path = format!("query-tasks/{}", text(&query["query_task_id"]));
    let lease = json!({"lease_owner":workflow["lease_owner"],"workflow_task_attempt":workflow["workflow_task_attempt"]});
    let asked = json!({"lease_owner":query["lease_owner"],"query_task_attempt":query["query_task_attempt"]});
    let result = envelope(Payload::Long(1));
    for (path, lease, extra) in [
        (format!("{workflow_path}/heartbeat"), &lease, json!({})),
        (format!("{workflow_path}/history"), &lease, json!({"next_history_page_token":"MQ=="})),
        (format!("{workflow_path}/cancellation-scopes/open"), &lease, json!({"sequence":1,"parent_scope_id":"root"})),
        (format!("{workflow_path}/cancellation-scopes/checkpoint"), &lease, json!({"checkpoint_id":"kept","start_sequence":1,
            "commands":[{"type":"start_timer","delay_seconds":60}]})),
        (format!("{workflow_path}/fail"), &lease, json!({"failure":{"message":"lost","type":"Lost"}})),
        (format!("{workflow_path}/complete"), &lease, json!({"commands":[{"type":"complete_workflow","result":result}]})),
        (format!("{query_path}/complete"), &asked, json!({"result":result})),
        (format!("{query_path}/fail"), &asked, json!({"failure":{"message":"lost","type":"Lost","reason":"query_rejected"}})),
    ] {
        let mut body = lease.clone();
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        if let Some(token) = token {
            body["registration_token"] = json!(token);
        }
        let (status, answer) = worker_call(app, &path, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}: {answer}");
        answers.push((path, said(&answer)));
    }
    answers
}

#[tokio::test]
async fn every_worker_route_says_that_it_has_no_record_of_the_worker() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let nobody = "0123456789abcdef0123456789abcdef";
    for (route, answer) in worker_routes(&app, "never-seen", nobody).await {
        assert_eq!(answer, NOT_REGISTERED, "{route}, never registered");
    }

    // A worker that proves its leases with its token, and one that doesn't.
    for (worker, proves) in [("keyed", true), ("plain", false)] {
        for replaced in [false, true] {
            let worker = format!("{worker}-{}", if replaced { "replaced" } else { "forgotten" });
            let capabilities = if proves { json!(["query_tasks","cooperative_cancellation","lease_registration_token"]) }
                else { json!(["query_tasks","cooperative_cancellation"]) };
            let token = register_worker(&app, &worker, capabilities.clone()).await;
            let run = start_on(&app, &worker, &format!("{worker}-asked")).await;
            let first = lease(&app, &worker, "workflow", &token).await;
            let mut waits = completion(&first, json!([{"type":"open_signal_wait","signal_name":"finish"}]));
            waits["registration_token"] = json!(token);
            let (status, body) = worker_call(&app, &format!("workflow-tasks/{}/complete", first["task_id"].as_str().unwrap()), waits).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let asking = {
                let (app, path) = (app.clone(), format!("/api/workflows/{worker}-asked/runs/{}/query/state", run["run_id"].as_str().unwrap()));
                tokio::spawn(async move { request(&app, "POST", &path, json!({})).await })
            };
            let query = lease(&app, &worker, "query", &token).await;
            start_on(&app, &worker, &format!("{worker}-held")).await;
            let workflow = lease(&app, &worker, "workflow", &token).await;

            if replaced {
                register_worker(&app, &worker, capabilities).await;
            } else {
                forget(&database, &worker).await;
            }
            // Without the token, a replacement can't be told from the worker
            // itself, so a plain worker's leases are only checked for a record.
            if proves || !replaced {
                for (route, answer) in task_routes(&app, &workflow, &query, proves.then_some(token.as_str())).await {
                    assert_eq!(answer == NOT_REGISTERED, !replaced, "{worker} {route}: {answer}");
                }
            }
            for (route, answer) in worker_routes(&app, &worker, &token).await {
                assert_eq!(answer == NOT_REGISTERED, !replaced, "{worker} {route}: {answer}");
            }
            asking.abort();
        }
    }
}

#[tokio::test]
async fn a_held_poll_says_why_its_registration_ended() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for kind in ["workflow", "activity"] {
        for replaced in [false, true] {
            let worker = format!("held-{kind}-{replaced}");
            let token = register_worker(&app, &worker, json!([])).await;
            let held = {
                let (app, worker, token) = (app.clone(), worker.clone(), token.clone());
                tokio::spawn(async move {
                    worker_call(&app, &format!("{kind}-tasks/poll"),
                        json!({"worker_id":worker,"task_queue":worker,"timeout_seconds":20,"registration_token":token})).await
                })
            };
            tokio::time::sleep(Duration::from_millis(500)).await;
            if replaced {
                register_worker(&app, &worker, json!([])).await;
            } else {
                forget(&database, &worker).await;
            }
            // The next look at the queue ends the poll.
            start_on(&app, &worker, &format!("{worker}-run")).await;
            let (status, answer) = held.await.unwrap();
            let expected = if replaced { (StatusCode::OK, "stale_worker_registration") } else { (StatusCode::CONFLICT, NOT_REGISTERED) };
            assert_eq!((status, said(&answer).as_str()), expected, "{worker}: {answer}");
        }
    }
}

/// An activity's result isn't lost with the record of the worker that ran it.
#[tokio::test]
async fn a_worker_without_a_record_still_hands_in_its_activity() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let token = register_worker(&app, "finishing", json!([])).await;
    start_on(&app, "finishing", "finishing-run").await;
    let task = lease(&app, "finishing", "workflow", &token).await;
    let commands = json!([{"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))}]);
    let (status, body) = worker_call(&app, &format!("workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()), completion(&task, commands)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let activity = lease(&app, "finishing", "activity", &token).await;
    forget(&database, "finishing").await;
    let (status, body) = worker_call(&app, &format!("activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
        json!({"lease_owner":"finishing","registration_token":token,"activity_attempt_id":activity["activity_attempt_id"],"result":envelope(Payload::Long(1))})).await;
    assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{body}");
}
