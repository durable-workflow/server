use super::{
    Runtime, activity_deliveries, capabilities_digest, observability_context, payload_limits,
    router,
};
use crate::codec::{Value as Payload, ValueCodec};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode, header},
};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const HTTP_BUDGET: usize = 32 * 1024;
const POLL: &str = "/api/worker/activity-tasks/poll";
const TOKEN: &str = "activity-poll-fixture";
const PARENT: &str = "00-741253e8cf144663995c41f074e0a112-5bd535fb17ed42af-01";

#[test]
fn activity_poll_uses_the_ordinary_budget_and_registration() {
    // Apply the actual request setting in an isolated process.
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::avro_json_activity_poll_tests::activity_poll_fixture",
            "--ignored",
        ])
        .env("DW_MAX_PAYLOAD_BYTES", HTTP_BUDGET.to_string())
        .status()
        .unwrap();
    assert!(status.success(), "activity poll HTTP qualification failed");
}

#[tokio::test]
#[ignore = "run by the isolated activity-poll qualification"]
async fn activity_poll_fixture() {
    assert_eq!(payload_limits::max_payload_bytes(), HTTP_BUDGET);
    qualification_and_legacy_fallback().await;
    response_budget_and_digest_fallback().await;
}

#[tokio::test]
async fn replacement_after_encoding_returns_the_original_binary_response() {
    use super::avro_json_egress::AFTER_ENCODE;
    use std::{sync::Arc, time::Duration};
    use tokio::sync::Notify;

    let directory = tempfile::tempdir().unwrap();
    let runtime = open(&directory).await.with_observability_context(true);
    let ordinary = router(runtime.clone());
    let fixture = router(runtime.clone().with_avro_json_activity_poll(true));
    let token = register(&fixture, true).await;
    schedule_with_origin(&runtime, "replaced-after-encode", 8, Some(PARENT)).await;
    let first = trace_poll(&ordinary, "before", &token).await.json();
    assert_eq!(
        first["task"][observability_context::FIELD],
        observability_context::envelope(PARENT)
    );
    let binary = poll(&ordinary, "before", Some(&token), false).await.json();
    assert!(binary["task"].get(observability_context::FIELD).is_none());
    let encoded = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let projection = AFTER_ENCODE.scope(
        (encoded.clone(), resume.clone()),
        trace_poll(&fixture, "before", &token),
    );
    let replacement = async {
        encoded.notified().await;
        let replacement = register(&fixture, true).await;
        assert_ne!(replacement, token);
        resume.notify_one();
        replacement
    };
    let (fallback, replacement) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(projection, replacement)
    })
    .await
    .expect("registration changed while the response was encoded");
    assert_eq!(fallback.json()["task"], binary["task"]);
    let current = trace_poll(&fixture, "after", &replacement).await.json();
    assert_eq!(arguments(&current)["codec"], "avro-json");
    assert_eq!(
        current["task"][observability_context::FIELD],
        observability_context::envelope(PARENT)
    );
    assert_ne!(
        current["task"]["activity_attempt_id"],
        binary["task"]["activity_attempt_id"]
    );
    runtime.close().await;
}

#[tokio::test]
async fn activity_origin_requires_the_original_opted_in_legacy_claim() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = open(&directory).await.with_observability_context(true);
    let app = router(runtime.clone());
    let token = register_worker(&app, &[]).await;
    schedule_with_origin(&runtime, "ordinary-origin", 8, Some(PARENT)).await;
    let ordinary = trace_poll(&app, "legacy", &token).await.json();
    assert_eq!(arguments(&ordinary)["codec"], "avro");
    assert_eq!(
        ordinary["task"][observability_context::FIELD],
        observability_context::envelope(PARENT)
    );

    let replay = trace_poll(&app, "legacy", &token).await.json();
    assert_eq!(replay["task"], ordinary["task"]);
    let plain = poll(&app, "legacy", Some(&token), false).await.json();
    assert!(plain["task"].get(observability_context::FIELD).is_none());
    assert_eq!(
        plain["task"]["activity_attempt_id"],
        ordinary["task"]["activity_attempt_id"]
    );

    let disabled = router(runtime.clone().with_observability_context(false));
    assert_eq!(
        trace_poll(&disabled, "legacy", &token).await.json()["task"],
        plain["task"]
    );

    let task = &ordinary["task"];
    let completion = runtime
        .complete_activity(
            task["task_id"].as_str().unwrap(),
            json!({
                "lease_owner":task["lease_owner"],"activity_attempt_id":task["activity_attempt_id"],
                "result":avro(&Payload::Null),
            }),
            "1.20",
        )
        .await
        .unwrap();
    assert_eq!(completion["recorded"], true);

    // A second request cannot add an opt-in to a receipt granted without it.
    schedule_with_origin(&runtime, "legacy-no-grant", 8, Some(PARENT)).await;
    let never_opted_in = poll(&app, "legacy-no-grant", Some(&token), false)
        .await
        .json();
    assert!(never_opted_in["task"].is_object());
    assert_eq!(
        trace_poll(&app, "legacy-no-grant", &token).await.json()["task"],
        never_opted_in["task"]
    );
    runtime.close().await;
}

async fn open(directory: &tempfile::TempDir) -> Runtime {
    Runtime::open(
        directory.path().join("activity.sqlite").to_str().unwrap(),
        "activity-poll-server-fixture".into(),
    )
    .await
    .unwrap()
    .with_role_tokens(Some(TOKEN.into()), None, None)
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    bytes: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).expect("worker JSON")
    }
}

async fn post(app: &Router, path: &str, body: Value, authenticate: bool, digest: bool) -> Reply {
    post_with_trace(app, path, body, authenticate, digest, false).await
}

async fn post_with_trace(
    app: &Router,
    path: &str,
    body: Value,
    authenticate: bool,
    digest: bool,
    trace: bool,
) -> Reply {
    let mut request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-durable-workflow-protocol-version", "1.20");
    if authenticate {
        request = request.header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    }
    if digest {
        request = request.header(capabilities_digest::HEADER, "none");
    }
    if trace {
        request = request.header(observability_context::POLL_HEADER, "1");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        bytes: to_bytes(body, 3 * HTTP_BUDGET).await.unwrap().to_vec(),
    }
}

async fn register(app: &Router, avro_json: bool) -> String {
    let mut flags = vec![activity_deliveries::CAPABILITY];
    if avro_json {
        flags.push(super::avro_json_egress::CAPABILITY);
    }
    register_worker(app, &flags).await
}

async fn register_worker(app: &Router, flags: &[&str]) -> String {
    let entry = json!({"supported":false,"minimum_protocol_version":"1.18"});
    let reply = post(
        app,
        "/api/worker/register",
        json!({
            "worker_id":"worker","task_queue":"activity","runtime":"rust",
            "supported_workflow_types":["echo"],"supported_activity_types":["echo"],
            "capabilities":flags,"capability_manifest":{
                "local_activities":entry,"worker_sessions":entry,"sticky_execution":entry,
            }
        }),
        true,
        false,
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let approval = reply.json();
    assert!(
        !approval["server_capabilities"]
            .to_string()
            .contains("avro-json")
    );
    approval["registration_token"].as_str().unwrap().to_owned()
}

fn avro(value: &Payload) -> Value {
    json!({"codec":"avro","blob":ValueCodec::new().unwrap().encode(value).unwrap()})
}

async fn schedule(runtime: &Runtime, workflow_id: &str, zero_bytes: usize) -> Value {
    schedule_with_origin(runtime, workflow_id, zero_bytes, None).await
}

async fn schedule_with_origin(
    runtime: &Runtime,
    workflow_id: &str,
    zero_bytes: usize,
    parent: Option<&str>,
) -> Value {
    runtime
        .start_with_observability_context(
            json!({"workflow_id":workflow_id,"workflow_type":"echo","task_queue":"activity","input":[]}),
            None,
            parent.map(observability_context::envelope),
        )
        .await
        .unwrap();
    let workflow = runtime
        .poll(
            json!({"worker_id":"worker","task_queue":"activity","timeout_seconds":0}),
            "workflow",
            "1.20",
        )
        .await
        .unwrap();
    let task = &workflow["task"];
    let arguments = avro(&Payload::Array(vec![Payload::Bytes(vec![0; zero_bytes])]));
    let completion = runtime.complete_workflow(
        task["task_id"].as_str().unwrap(),
        json!({
            "lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "commands":[{"type":"schedule_activity","activity_type":"echo","arguments":arguments,
                "schedule_to_start_timeout":600}]
        }),
        None,
        Some("1.20"),
    ).await.unwrap();
    assert_eq!(completion["recorded"], true);
    arguments
}

async fn poll(app: &Router, request_id: &str, token: Option<&str>, digest: bool) -> Reply {
    poll_with_trace(app, request_id, token, digest, false).await
}

async fn trace_poll(app: &Router, request_id: &str, token: &str) -> Reply {
    poll_with_trace(app, request_id, Some(token), false, true).await
}

async fn poll_with_trace(
    app: &Router,
    request_id: &str,
    token: Option<&str>,
    digest: bool,
    trace: bool,
) -> Reply {
    let body = json!({
        "worker_id":"worker","task_queue":"activity","timeout_seconds":0,
        "poll_request_id":request_id,"registration_token":token,
    });
    let response = post_with_trace(app, POLL, body, true, digest, trace).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.headers[header::CONTENT_TYPE], "application/json");
    response
}

fn arguments(answer: &Value) -> &Value {
    &answer["task"]["arguments"]
}

async fn qualification_and_legacy_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = open(&directory).await;
    let ordinary = router(runtime.clone());
    let fixture = router(runtime.clone().with_avro_json_activity_poll(true));
    let first_token = register(&fixture, true).await;
    let expected = schedule(&runtime, "auth-work", 8).await;
    let unauthorized = post(
        &fixture,
        POLL,
        json!({
            "worker_id":"worker","task_queue":"activity","timeout_seconds":0,
            "poll_request_id":"initial","registration_token":first_token,
        }),
        false,
        false,
    )
    .await;
    assert_eq!(unauthorized.status, StatusCode::UNAUTHORIZED);

    let binary = poll(&ordinary, "initial", Some(&first_token), false)
        .await
        .json();
    assert_eq!(binary["task"]["admission_required"], true);
    assert_eq!(arguments(&binary), &expected);
    let alternate = poll(&fixture, "initial", Some(&first_token), false)
        .await
        .json();
    assert_eq!(arguments(&alternate)["codec"], "avro-json");
    let codec = ValueCodec::new().unwrap();
    let round_trip = codec
        .transcode_avro_json(
            &serde_json::to_vec(&arguments(&alternate)["value"]).unwrap(),
            HTTP_BUDGET,
        )
        .unwrap();
    assert_eq!(Some(round_trip.as_str()), expected["blob"].as_str());
    assert!(
        !alternate["server_capabilities"]
            .to_string()
            .contains("avro-json")
    );

    assert_eq!(
        poll(&fixture, "initial", None, false).await.json()["task"],
        binary["task"]
    );
    let anonymous = router(
        runtime
            .clone()
            .with_avro_json_activity_poll(true)
            .with_auth_options(true, false),
    );
    let anonymous_response = post(
        &anonymous,
        POLL,
        json!({
            "worker_id":"worker","task_queue":"activity","timeout_seconds":0,
            "poll_request_id":"initial","registration_token":first_token,
        }),
        false,
        false,
    )
    .await;
    assert_eq!(anonymous_response.json()["task"], binary["task"]);

    let replacement = register(&fixture, true).await;
    assert!(replacement != first_token);
    let stale_token = poll(&fixture, "replacement", Some(&first_token), false)
        .await
        .json();
    let live = poll(&fixture, "replacement", Some(&replacement), false)
        .await
        .json();
    assert_eq!(stale_token["task"]["task_id"], binary["task"]["task_id"]);
    assert_ne!(
        stale_token["task"]["activity_attempt_id"],
        binary["task"]["activity_attempt_id"]
    );
    assert_eq!(
        live["task"]["activity_attempt_id"],
        stale_token["task"]["activity_attempt_id"]
    );
    assert_eq!(arguments(&stale_token), &expected);
    assert_eq!(arguments(&live)["codec"], "avro-json");

    let legacy = register(&fixture, false).await;
    let legacy_response = poll(&fixture, "legacy", Some(&legacy), false).await.json();
    assert_eq!(legacy_response["task"]["admission_required"], true);
    assert_eq!(arguments(&legacy_response), &expected);
    runtime.close().await;
}

async fn response_budget_and_digest_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = open(&directory).await;
    let fixture = router(runtime.clone().with_avro_json_activity_poll(true));
    let token = register(&fixture, true).await;
    schedule(&runtime, "small-job", 8).await;
    let small = poll(&fixture, "small", Some(&token), false).await;
    let small_tagged = poll(&fixture, "small", Some(&token), true).await;
    assert_eq!(arguments(&small_tagged.json())["codec"], "avro-json");
    assert!(
        small_tagged
            .headers
            .contains_key(capabilities_digest::HEADER)
    );
    let digest_growth = small_tagged.bytes.len() - small.bytes.len();
    assert!(digest_growth > 0);

    // Leave enough space for the ordinary JSON body. Adding the negotiated
    // digest member pushes the same projected body over its budget.
    let fixed_bytes = small.bytes.len() - 8 * 6;
    let target = HTTP_BUDGET - digest_growth / 2;
    let expanded_bytes = (target - fixed_bytes) / 6;
    let binary = schedule(&runtime, "large-job", expanded_bytes).await;
    let projected = poll(&fixture, "large", Some(&token), false).await;
    let projected_json = projected.json();
    assert_eq!(arguments(&projected_json)["codec"], "avro-json");
    assert!(projected.bytes.len() <= HTTP_BUDGET);
    assert!(projected.bytes.len() + digest_growth > HTTP_BUDGET);

    let fallback = poll(&fixture, "large", Some(&token), true).await;
    let fallback_json = fallback.json();
    let ordinary = poll(&fixture, "large", None, true).await.json();
    assert_eq!(arguments(&fallback_json), &binary);
    assert_eq!(fallback_json["task"], ordinary["task"]);
    assert_eq!(
        fallback_json["server_capabilities"],
        ordinary["server_capabilities"]
    );
    assert!(fallback.headers.contains_key(capabilities_digest::HEADER));

    let envelope_limit = serde_json::to_vec(arguments(&projected_json))
        .unwrap()
        .len()
        - 1;
    assert!(binary["blob"].as_str().unwrap().len() < envelope_limit);
    let limited = router(
        runtime
            .clone()
            .with_structural_limits(super::StructuralLimits {
                payload_bytes: Some(envelope_limit),
                ..Default::default()
            })
            .with_avro_json_activity_poll(true),
    );
    let limited_reply = poll(&limited, "large", Some(&token), false).await.json();
    assert_eq!(arguments(&limited_reply), &binary);
    runtime.close().await;
}
