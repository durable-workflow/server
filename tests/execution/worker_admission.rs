use super::*;

// Server 2.10.0 `WorkerController::register`: Laravel's request rules, with
// `capability_manifest` required from protocol 1.18, then the capability
// guards in PHP's order. These tests use the server's own router, without
// the SDK-style manifest the other tests' router adds.

async fn app() -> (TestDatabase, Router) {
    let database = TestDatabase::new().await;
    let app = published_schemas::checked(durable_workflow_server::runtime::router(database.open().await.unwrap()));
    (database, app)
}

fn affinity(local: bool, sessions: bool, sticky: bool) -> Value {
    let entry = |supported: bool| json!({"supported": supported, "minimum_protocol_version": "1.18"});
    json!({"local_activities": entry(local), "worker_sessions": entry(sessions), "sticky_execution": entry(sticky)})
}

async fn register_at(app: &Router, version: &str, fields: Value) -> (StatusCode, Value) {
    let mut body = json!({"worker_id": "admitted", "task_queue": "test", "runtime": "php"});
    for (field, value) in fields.as_object().unwrap() {
        body[field] = value.clone();
    }
    request_protocol(app, "POST", "/api/worker/register", body, version).await
}

#[tokio::test]
async fn the_manifest_is_required_from_protocol_1_18() {
    let (_database, app) = app().await;
    let (status, body) = published_schemas::refusing("registration without a capability manifest",
        register_at(&app, "1.19", json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "validation_failed");
    assert_eq!(body["errors"]["capability_manifest"], json!(["The capability manifest field is required."]), "{body}");
    // `WorkerProtocol::json` names the protocol on refusals too.
    assert_eq!(body["protocol_version"], "1.20");
    assert!(body["server_capabilities"].is_object(), "{body}");

    let (status, body) = published_schemas::refusing("registration below protocol 1.18 without a capability manifest",
        register_at(&app, "1.17", json!({}))).await;
    assert_eq!(status, StatusCode::CREATED, "an older worker needs no manifest: {body}");

    let (status, body) = published_schemas::refusing("capability manifest missing entries and fields",
        register_at(&app, "1.19", json!({"capability_manifest": {"local_activities": {}}}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["errors"],
        json!({
            "capability_manifest": ["The capability manifest field must contain entries for: local_activities, worker_sessions, sticky_execution."],
            "capability_manifest.local_activities.supported": ["The capability_manifest.local_activities.supported field is required."],
            "capability_manifest.local_activities.minimum_protocol_version": ["The capability_manifest.local_activities.minimum_protocol_version field is required."],
        }),
        "{body}"
    );

    let mut manifest = affinity(false, false, false);
    manifest["worker_sessions"] = json!("no");
    let (status, body) = published_schemas::refusing("scalar capability manifest entry",
        register_at(&app, "1.19", json!({"capability_manifest": manifest}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["errors"], json!({
        "capability_manifest.worker_sessions": ["The capability_manifest.worker_sessions field must be an object."],
        "capability_manifest.worker_sessions.supported": ["The capability_manifest.worker_sessions.supported field is required."],
        "capability_manifest.worker_sessions.minimum_protocol_version": ["The capability_manifest.worker_sessions.minimum_protocol_version field is required."],
    }), "{body}");
}

#[tokio::test]
async fn registration_fields_follow_php_rules() {
    let (_database, app) = app().await;
    let manifest = affinity(false, false, false);
    let (status, body) = published_schemas::refusing("unknown runtime and invalid registration fields",
        register_at(&app, "1.19", json!({"capability_manifest": manifest, "runtime": "cobol",
            "process_metrics": {"cpu_percent": "high"}, "heartbeat_interval_seconds": 0}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["errors"],
        json!({
            "runtime": ["The selected runtime is invalid."],
            "process_metrics.cpu_percent": ["The process metrics.cpu percent field must be a number."],
            "heartbeat_interval_seconds": ["The heartbeat interval seconds field must be at least 1."],
        }),
        "{body}"
    );

    // An unnamed worker gets a ULID; strings are trimmed and the manifest is
    // stored normalized.
    let mut manifest = affinity(false, false, false);
    manifest["local_activities"]["implementation"] = json!("  sdk  ");
    manifest["local_activities"]["extra"] = json!("dropped");
    let (status, body) = published_schemas::refusing("empty worker_id and unknown manifest field, which PHP accepts",
        register_at(&app, "1.19", json!({"worker_id": "", "task_queue": " test ", "capability_manifest": manifest}))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let worker_id = body["worker_id"].as_str().unwrap();
    assert_eq!(worker_id.len(), 26, "{body}");
    let (status, described) = request(&app, "GET", &format!("/api/workers/{worker_id}"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    assert_eq!(described["task_queue"], "test", "{described}");
    assert_eq!(
        described["capability_manifest"]["local_activities"],
        json!({"supported": false, "minimum_protocol_version": "1.18", "implementation": "sdk"}),
        "{described}"
    );
}

#[tokio::test]
async fn capability_guards_refuse_like_php() {
    let (_database, app) = app().await;
    let manifest = affinity(false, false, false);
    let refused = |capabilities: Value, version: &'static str, manifest: Value| {
        let app = app.clone();
        async move {
            let without_manifest = manifest.is_null();
            let call = register_at(&app, version, json!({"capabilities": capabilities, "capability_manifest": manifest}));
            let (status, body) = if without_manifest {
                published_schemas::refusing("registration below protocol 1.18 with a null capability manifest", call).await
            } else {
                call.await
            };
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["registered"], false, "{body}");
            assert_eq!(body["protocol_version"], "1.20", "{body}");
            body
        }
    };

    // The flat capability and the structured flag must agree.
    let body = refused(json!(["worker_sessions"]), "1.19", manifest.clone()).await;
    assert_eq!((body["reason"].as_str(), body["capability"].as_str()), (Some("worker_capability_manifest_mismatch"), Some("worker_sessions")), "{body}");
    let body = refused(json!([]), "1.19", affinity(false, false, true)).await;
    assert_eq!(body["capability"], "sticky_execution", "{body}");

    // An advertised capability needs its floor at 1.18 or later and met.
    let mut low = affinity(true, false, false);
    low["local_activities"]["minimum_protocol_version"] = json!("1.17");
    let body = refused(json!(["local_activities"]), "1.19", low).await;
    assert_eq!(body["reason"], "worker_capability_protocol_floor_mismatch", "{body}");
    let mut high = affinity(true, false, false);
    high["local_activities"]["minimum_protocol_version"] = json!("1.21");
    let body = refused(json!(["local_activities"]), "1.20", high).await;
    assert_eq!(body["reason"], "worker_capability_protocol_floor_mismatch", "{body}");
    assert_eq!(body["remediation"], "Advertise local_activities only from a worker targeting protocol 1.18 or newer.");

    // Cooperative cancellation and what builds on it need protocol 1.20.
    let body = refused(json!(["cooperative_cancellation"]), "1.19", manifest.clone()).await;
    assert_eq!(body["reason"], "cooperative_cancellation_protocol_mismatch", "{body}");
    assert_eq!(body["requested_version"], "1.19");
    let body = refused(json!(["prepared_local_activities"]), "1.20", manifest.clone()).await;
    assert_eq!(body["reason"], "prepared_local_activity_capability_mismatch", "{body}");
    assert_eq!(body["required_capability"], "cooperative_cancellation");
    let body = refused(json!(["cooperative_cancellation", "prepared_local_activity_groups"]), "1.20", manifest.clone()).await;
    assert_eq!(body["reason"], "prepared_local_activity_group_capability_mismatch", "{body}");
    let body = refused(json!(["prepared_local_activity_cancellation_policies"]), "1.20", manifest.clone()).await;
    assert_eq!(body["reason"], "prepared_local_activity_cancellation_policy_capability_mismatch", "{body}");
    let body = refused(json!(["nexus_cooperative_cancellation"]), "1.20", manifest.clone()).await;
    assert_eq!(body["reason"], "nexus_cooperative_cancellation_capability_mismatch", "{body}");

    // Workflow metadata and message streams have their own floors.
    let body = refused(json!(["memo_upserts"]), "1.13", Value::Null).await;
    assert_eq!(
        (body["reason"].as_str(), body["capability"].as_str(), body["minimum_protocol_version"].as_str()),
        (Some("workflow_metadata_capability_protocol_mismatch"), Some("memo_upserts"), Some("1.14")),
        "{body}"
    );
    assert_eq!(body["remediation"], "Advertise memo_upserts only while sending worker protocol 1.14 or newer.");
    let body = refused(json!(["typed_search_attributes"]), "1.15", Value::Null).await;
    assert_eq!(body["capability"], "typed_search_attributes", "{body}");
    let body = refused(json!(["message_streams"]), "1.14", Value::Null).await;
    assert_eq!(body["reason"], "message_streams_unavailable", "{body}");

    // At 1.20 a cooperative worker with matching flags registers.
    let (status, body) = register_at(&app, "1.20", json!({"capabilities": ["cooperative_cancellation", "local_activities"],
        "capability_manifest": affinity(true, false, false)})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn unadvertised_affinity_accepts_older_workers_and_replaces_prior_support() {
    let (_database, app) = app().await;
    let mut unsupported = affinity(false, false, false);
    unsupported["local_activities"]["minimum_protocol_version"] = json!("1.13");
    unsupported["worker_sessions"] = json!({"supported": false});
    unsupported["sticky_execution"] = json!({"supported": false});
    let (status, body) = published_schemas::refusing("integer supported flag, which PHP reads as false",
        register_at(&app, "1.13", json!({"capability_manifest": unsupported}))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["capability_manifest"]["local_activities"], unsupported["local_activities"]);
    assert_eq!(body["capability_manifest"]["worker_sessions"], affinity(false, false, false)["worker_sessions"]);
    assert_eq!(body["capability_manifest"]["sticky_execution"], affinity(false, false, false)["sticky_execution"]);

    let (status, body) = published_schemas::refusing("integer supported flag, which PHP reads as false",
        register_at(&app, "1.18", json!({
            "capabilities": ["local_activities"], "capability_manifest": unsupported,
        }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "worker_capability_manifest_mismatch");

    let mut malformed = unsupported.clone();
    malformed["local_activities"]["minimum_protocol_version"] = json!("invalid");
    let (status, body) = published_schemas::refusing("malformed minimum_protocol_version",
        register_at(&app, "1.18", json!({"capability_manifest": malformed}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "worker_capability_protocol_floor_mismatch");

    let mut positive = affinity(true, false, false);
    let (status, body) = register_at(&app, "1.17", json!({
        "capabilities": ["local_activities"], "capability_manifest": positive,
    })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "worker_capability_protocol_floor_mismatch");

    let (status, body) = register_at(&app, "1.18", json!({
        "capabilities": ["local_activities"], "capability_manifest": positive,
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["capabilities"], json!(["local_activities"]));

    positive["local_activities"] = json!({"supported": true});
    let (status, body) = published_schemas::refusing("supported entry without minimum_protocol_version",
        register_at(&app, "1.18", json!({
            "capabilities": ["local_activities"], "capability_manifest": positive,
        }))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body["errors"]["capability_manifest.local_activities.minimum_protocol_version"].is_array(), "{body}");

    let (status, body) = published_schemas::refusing("integer supported flag, which PHP reads as false",
        register_at(&app, "1.18", json!({
            "capabilities": [], "capability_manifest": unsupported,
        }))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, worker) = request(&app, "GET", "/api/workers/admitted", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{worker}");
    assert_eq!(worker["capabilities"], json!([]), "{worker}");
    assert_eq!(worker["capability_manifest"]["local_activities"], unsupported["local_activities"], "{worker}");
}

#[tokio::test]
async fn parallel_group_policy_registration_preserves_the_canonical_descriptor() {
    let (_database, app) = app().await;
    let name = "parallel_group_policies";
    let mut manifest = affinity(false, false, false);
    manifest[name] = json!({"supported": true, "version": 1, "policies": ["settle", "propagate"]});
    let registration = json!({"capabilities": [name], "capability_manifest": manifest});
    let (status, accepted) = register_at(&app, "1.20", registration.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{accepted}");
    let canonical = json!({"supported": true, "version": 1, "policies": ["propagate", "settle"]});
    assert_eq!(accepted["capability_manifest"][name], canonical);
    assert_eq!(accepted["capabilities"], json!([name]));
    assert_eq!(accepted["server_capabilities"][name], json!({
        "supported": true, "version": 1, "policies": ["propagate", "cancel_remaining", "settle"],
    }));

    let mut malformed = vec![
        json!({"capabilities": [name], "capability_manifest": affinity(false, false, false)}),
        json!({"capability_manifest": manifest}),
        json!({"capabilities": [{(name): canonical}], "capability_manifest": manifest}),
        json!({"capabilities": [name], (name): canonical, "capability_manifest": affinity(false, false, false)}),
        json!({"capabilities": [" parallel_group_policies "], "capability_manifest": affinity(false, false, false)}),
    ];
    for descriptor in [
        Value::Null,
        json!([]),
        json!({"supported": true, "version": 1}),
        json!({"supported": true, "version": 1, "policies": ["propagate"], "extra": true}),
        json!({"supported": false, "version": 1, "policies": ["propagate"]}),
        json!({"supported": "true", "version": 1, "policies": ["propagate"]}),
        json!({"supported": true, "version": true, "policies": ["propagate"]}),
        json!({"supported": true, "version": 1.0, "policies": ["propagate"]}),
        json!({"supported": true, "version": "1", "policies": ["propagate"]}),
        json!({"supported": true, "version": 2, "policies": ["propagate"]}),
        json!({"supported": true, "version": 1, "policies": "propagate"}),
        json!({"supported": true, "version": 1, "policies": []}),
        json!({"supported": true, "version": 1, "policies": [" propagate "]}),
        json!({"supported": true, "version": 1, "policies": ["propagate", "propagate"]}),
        json!({"supported": true, "version": 1, "policies": [true]}),
    ] {
        let mut invalid = registration.clone();
        invalid["capability_manifest"][name] = descriptor;
        malformed.push(invalid);
    }
    for mut invalid in malformed {
        invalid["task_queue"] = json!("different-queue");
        let (status, rejected) = published_schemas::refusing("invalid parallel group policy registration vector",
            register_at(&app, "1.20", invalid.clone())).await;
        assert_eq!(status, StatusCode::CONFLICT, "request={invalid} response={rejected}");
        assert_eq!(rejected["registered"], false, "{rejected}");
    }
    let (status, described) = request(&app, "GET", "/api/workers/admitted", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    assert_eq!(described["task_queue"], "test", "{described}");
    assert_eq!(described["capability_manifest"][name], canonical, "{described}");
    assert_eq!(described["capability_manifest"]["worker_sessions"], affinity(false, false, false)["worker_sessions"]);
}

// Server #1984: a worker written without an SDK registers as `other`, with
// optional free text about what it runs on.
#[tokio::test]
async fn a_worker_without_an_sdk_registers_as_other() {
    let (_database, app) = app().await;
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    let runtimes = &info["worker_protocol"]["worker_runtimes"];
    assert_eq!(runtimes["neutral"], "other", "{runtimes}");
    assert_eq!(runtimes["runtime_detail"]["max_characters"], 128, "{runtimes}");
    // Every advertised runtime registers. Only SDK names carry version ranges.
    for runtime in runtimes["accepted"].as_array().unwrap() {
        let (status, body) = register_at(&app, "1.20", json!({"worker_id": format!("runs-{}", runtime.as_str().unwrap()),
            "runtime": runtime, "capability_manifest": affinity(false, false, false)})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(&body["runtime"], runtime, "{body}");
        assert!(body.get("runtime_detail").is_none(), "{body}");
    }
    assert!(info["supported_sdk_versions"].get("other").is_none(), "{info}");
    assert!(info["client_compatibility"]["clients"].get("other").is_none(), "{info}");

    // The detail is trimmed, stored as sent otherwise, and shown as is.
    let detail = "bash 5.2, <b>curl</b> & jq λ";
    let register = |detail: Value| register_at(&app, "1.20", json!({"runtime": "other", "runtime_detail": detail,
        "sdk_version": "0.0.1", "supported_activity_types": ["act"], "process_metrics": {"process_id": 7},
        "capability_manifest": affinity(false, false, false)}));
    let (status, body) = register(json!(format!("  {detail} "))).await;
    assert_eq!((status, &body["runtime_detail"]), (StatusCode::CREATED, &json!(detail)), "{body}");
    let shown = async || {
        let (status, worker) = request(&app, "GET", "/api/workers/admitted", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{worker}");
        assert_eq!(worker["runtime"], "other", "{worker}");
        let metrics = worker["process_metrics"].as_object().unwrap();
        assert!(!metrics.keys().any(|key| key.contains("runtime")), "{worker}");
        let (_, listed) = request(&app, "GET", "/api/workers?task_queue=test", Value::Null).await;
        let entry = listed["workers"].as_array().unwrap().iter().find(|entry| entry["worker_id"] == "admitted").unwrap();
        assert_eq!(entry["runtime_detail"], worker["runtime_detail"], "{listed}");
        let (status, queue) = request(&app, "GET", "/api/task-queues/test", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{queue}");
        let pollers = queue["pollers"].as_array().unwrap();
        let poller = pollers.iter().find(|poller| poller["worker_id"] == "admitted").unwrap();
        assert_eq!((&poller["runtime"], &poller["runtime_detail"]), (&json!("other"), &worker["runtime_detail"]), "{queue}");
        assert!(pollers.iter().any(|poller| poller["worker_id"] == "runs-rust" && poller["runtime_detail"].is_null()), "{queue}");
        worker["runtime_detail"].clone()
    };
    assert_eq!(shown().await, detail);

    // Heartbeats keep it, with and without process metrics.
    for heartbeat in [json!({"worker_id": "admitted"}), json!({"worker_id": "admitted", "process_metrics": {"memory_bytes": 9}})] {
        let (status, body) = request(&app, "POST", "/api/worker/heartbeat", heartbeat).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(shown().await, detail);
    }
    // A worker cannot set it through its process metrics.
    let (status, body) = request(&app, "POST", "/api/worker/heartbeat",
        json!({"worker_id": "admitted", "process_metrics": {"_runtime_detail": "forged", "memory_bytes": 9}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(shown().await, detail);

    // The bound counts characters, and a new registration replaces the detail.
    let longest = "λ".repeat(128);
    assert_eq!(register(json!(longest)).await.0, StatusCode::CREATED);
    assert_eq!(shown().await, longest);
    for refused in [json!("λ".repeat(129)), json!("a\u{1b}[31mb"), json!("a\nb"), json!("a\u{202e}b"), json!(7)] {
        let (status, body) = published_schemas::refusing("a runtime detail that is too long, not text or not displayable",
            register(refused.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}: {body}");
        assert!(body["errors"]["runtime_detail"].is_array(), "{refused}: {body}");
        assert_eq!(shown().await, longest, "a refused registration changes nothing");
    }
    for cleared in [json!(""), Value::Null] {
        assert_eq!(register(json!("set")).await.0, StatusCode::CREATED);
        let (status, body) = register(cleared).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body.get("runtime_detail").is_none(), "{body}");
        assert_eq!(shown().await, Value::Null);
    }
}
