use super::*;

fn registration(owner: &str, queue: &str) -> Value {
    json!({"worker_id":owner,"task_queue":queue,"runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":["activity"]})
}

fn assert_granted(result: &Value) -> &Value {
    assert_eq!(result["leased"], true);
    assert_eq!(result.as_object().unwrap().len(), 2);
    let answer = &result["answer"];
    let vectors: Value = serde_json::from_str(include_str!("../../resources/platform-protocol-specs/carried-poll-v1-vectors.json")).unwrap();
    let keys: std::collections::BTreeSet<_> = answer.as_object().unwrap().keys().map(String::as_str).collect();
    let expected: std::collections::BTreeSet<_> = vectors["answer_contract"]["keys"].as_array().unwrap().iter().map(|key| key.as_str().unwrap()).collect();
    assert_eq!(keys, expected);
    assert_eq!(answer["poll_status"], "leased");
    assert_eq!(answer["protocol_version"], "1.20");
    assert!(answer["server_capabilities"].is_object());
    assert!(chrono::DateTime::parse_from_rfc3339(answer["server_time"].as_str().unwrap()).is_ok());
    answer
}

#[tokio::test]
async fn normalization_pending_http_refusal_has_the_closed_worker_envelope() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let registered = request(&app, "POST", "/api/worker/register", registration("owner", "normalization-http")).await;
    assert_eq!(registered.0, StatusCode::CREATED);
    let started = request(&app, "POST", "/api/workflows", json!({"workflow_id":"normalization-http-ready",
        "workflow_type":"echo","task_queue":"normalization-http","input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(started.0, StatusCode::CREATED);
    // A still-live opaque predecessor binding forces the real ordinary
    // route through its pre-claim refusal and worker-response wrapper.
    let expires = chrono::Utc::now().timestamp() + 60;
    let key_column = if matches!(&database, TestDatabase::MySql { .. }) { "`key`" } else { "\"key\"" };
    database.execute(sqlx::AssertSqlSafe(format!(
        "INSERT INTO dw_query_cache ({key_column},value,expiration) VALUES ('dw-native-workflow-poll:http-predecessor','{{\"task_kinds\":[\"workflow\"]}}',{expires})"
    ))).await;
    let poll = json!({"worker_id":"owner","task_queue":"normalization-http","poll_request_id":"original-id","timeout_seconds":0});
    let refused = request(&app, "POST", "/api/worker/workflow-tasks/poll", poll.clone()).await;
    let vectors: Value = serde_json::from_str(include_str!("../../resources/platform-protocol-specs/carried-poll-v1-vectors.json")).unwrap();
    assert_eq!(refused.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(u64::from(refused.0.as_u16()), vectors["normalization_refusal_contract"]["http_status"].as_u64().unwrap());
    let expected_keys: std::collections::BTreeSet<_> = vectors["normalization_refusal_contract"]["http_keys"].as_array().unwrap()
        .iter().map(|value| value.as_str().unwrap()).collect();
    let actual_keys: std::collections::BTreeSet<_> = refused.1.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(actual_keys, expected_keys, "test the actual route envelope, not a naked runtime error");
    let mut expected = vectors["normalization_refusal_contract"]["http_example"].clone();
    assert!(refused.1["server_capabilities"].is_object());
    for (capability, value) in expected["server_capabilities"].as_object().unwrap() {
        assert_eq!(refused.1["server_capabilities"][capability], *value);
    }
    // The schema permits unrelated capability members. Bind their actual
    // map to the normal registration while comparing every closed field to
    // the same wire example the PHP schema validator consumes.
    expected["server_capabilities"] = registered.1["server_capabilities"].clone();
    assert_eq!(refused.1, expected);
    database.execute(sqlx::AssertSqlSafe(format!("DELETE FROM dw_query_cache WHERE {key_column}='dw-native-workflow-poll:http-predecessor'"))).await;
    let claimed = request(&app, "POST", "/api/worker/workflow-tasks/poll", poll).await;
    assert_eq!(claimed.0, StatusCode::OK);
    assert_eq!(claimed.1["task"]["run_id"], started.1["run_id"]);
    assert_eq!(claimed.1["task"]["workflow_task_attempt"], 1, "the refused route did not take an earlier lease");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn carried_activity_vectors_and_lost_completion_ack_preserve_the_original_lease() {
    let vectors: Value = serde_json::from_str(include_str!(
        "../../resources/platform-protocol-specs/carried-poll-v1-vectors.json"
    )).unwrap();
    assert_eq!(vectors["schema"], "durable-workflow.carried-poll-v1");
    assert_eq!(vectors["capability"], "workflow_task_completion_activity_poll");
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let mut seen = std::collections::BTreeSet::new();
    for vector in vectors["cases"].as_array().unwrap() {
        let id = vector["id"].as_str().unwrap();
        assert!(seen.insert(id));
        let owner = format!("carrier-{id}");
        let queue = format!("carrier-{id}");
        for worker in [&owner, &format!("other-{id}")] {
            assert_eq!(request(&app, "POST", "/api/worker/register", registration(worker, &queue)).await.0, StatusCode::CREATED);
        }
        let run = request(&app, "POST", "/api/workflows", json!({"workflow_id":format!("carried-{id}"),
            "workflow_type":"echo","task_queue":queue,"input":envelope(Payload::Array(vec![]))})).await;
        assert_eq!(run.0, StatusCode::CREATED, "{}", run.1);
        let poll = json!({"worker_id":owner,"task_queue":queue,"timeout_seconds":0});
        let task = request(&app, "POST", "/api/worker/workflow-tasks/poll", poll.clone()).await.1["task"].clone();
        assert!(task.is_object());
        let commands = if vector["schedule_activity"] == true {
            json!([{"type":"schedule_activity","activity_type":"activity","arguments":envelope(Payload::Array(vec![]))}])
        } else {
            json!([{"type":"record_side_effect","result":envelope(Payload::Null)}])
        };
        let mut body = completion(&task, commands);
        let mut carried = vector["activity_poll"].clone();
        if let Some(fields) = carried.as_object_mut() {
            fields.insert("worker_id".into(), if fields["worker_id"] == "owner" { json!(owner) } else { json!(format!("other-{id}")) });
            fields.insert("task_queue".into(), if fields["task_queue"] == "queue" { json!(queue) } else { json!("different") });
            body["activity_poll"] = carried.clone();
        }
        let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
        let complete = request(&app, "POST", &path, body.clone());
        let done = if matches!(id, "missing-request-id" | "blank-request-id" | "unknown-field" | "invalid-timeout") {
            published_schemas::refusing("invalid carried activity poll, which the server omits", complete).await
        } else {
            complete.await
        };
        assert_eq!(done.0, StatusCode::OK, "{id}: {}", done.1);
        assert_eq!(done.1["recorded"], true, "{id}: {}", done.1);
        assert_eq!(done.1["server_capabilities"]["workflow_task_completion_activity_poll"], true);
        match vector["expected_result"].as_str().unwrap() {
            "omitted" => assert!(done.1.get("activity_poll").is_none(), "{id}: {}", done.1),
            "empty" => assert_eq!(done.1["activity_poll"], json!({"leased":false}), "{id}"),
            "leased" => {
                assert_granted(&done.1["activity_poll"]);
                // Treat the initial answer as lost. Repeating the completion
                // cannot allocate a second lease; recover with the original ID.
                let repeated = request(&app, "POST", &path, body).await;
                assert_eq!(repeated.0, StatusCode::OK, "{}", repeated.1);
                assert_eq!(repeated.1["recorded"], false);
                assert_eq!(repeated.1["reason"], "already_completed");
                assert!(repeated.1.get("activity_poll").is_none());
                let first = request(&app, "POST", "/api/worker/activity-tasks/poll", carried.clone()).await;
                assert_eq!(first.0, StatusCode::OK, "{}", first.1);
                assert_poll_replay(assert_granted(&done.1["activity_poll"]), &first.1, "embedded activity answer is the normal poll envelope");
                assert_eq!(first.1["task"]["lease_owner"], owner);
                assert_eq!(first.1["task"]["attempt_number"], 1);
                assert!(first.1["task"]["ready_age_ms"].is_u64());
                let replay = request(&app, "POST", "/api/worker/activity-tasks/poll", carried.clone()).await;
                assert_eq!(replay.0, StatusCode::OK, "{}", replay.1);
                assert_poll_replay(&first.1, &replay.1, "the raw original ID recovers every immutable lease field");
                if id.starts_with("raw-custom-trim-") {
                    let mut distinct = carried.clone();
                    distinct["poll_request_id"] = json!("raw-original");
                    let empty = request(&app, "POST", "/api/worker/activity-tasks/poll", distinct).await;
                    assert_eq!(empty.0, StatusCode::OK, "{}", empty.1);
                    assert!(empty.1["task"].is_null(), "activity identities remain opaque, unlike workflow IDs");
                    let recovered = request(&app, "POST", "/api/worker/activity-tasks/poll", carried.clone()).await;
                    assert_eq!(recovered.0, StatusCode::OK, "{}", recovered.1);
                    assert_poll_replay(&first.1, &recovered.1, "the unchanged raw activity ID still recovers its original receipt");
                }
                if id == "leased" {
                    database.execute("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE task_type='activity' AND queue='carrier-leased'").await;
                    let expired = request(&app, "POST", "/api/worker/activity-tasks/poll", carried.clone()).await;
                    assert_eq!(expired.0, StatusCode::CONFLICT, "{}", expired.1);
                    assert_eq!(expired.1["reason"], vectors["recovery"]["expiry"]);
                }
                // Registering again keeps a live activity lease, so its
                // receipt still answers, and never revives an expired one.
                assert_eq!(request(&app, "POST", "/api/worker/register", registration(&owner, &queue)).await.0, StatusCode::CREATED);
                let replaced = request(&app, "POST", "/api/worker/activity-tasks/poll", carried).await;
                if id == "leased" {
                    assert_eq!(replaced.0, StatusCode::CONFLICT, "{}", replaced.1);
                    assert_eq!(replaced.1["reason"], "poll_cached_task_expired");
                } else {
                    assert_eq!(replaced.0, StatusCode::OK, "{}", replaced.1);
                    assert_poll_replay(&first.1, &replaced.1, "the lease is still its owner's after a registration");
                }
            }
            unexpected => panic!("unknown vector result: {unexpected}"),
        }
    }
    assert_eq!(seen.len(), 13);
    runtime.close().await;
    drop(app);
    database.remove().await;
}

#[tokio::test]
async fn carried_workflow_vectors_preserve_activity_completion_and_normal_poll_identity() {
    let vectors: Value = serde_json::from_str(include_str!(
        "../../resources/platform-protocol-specs/carried-poll-v1-vectors.json"
    )).unwrap();
    assert_eq!(vectors["workflow_capability"], "activity_completion_workflow_poll");
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let mut seen = std::collections::BTreeSet::new();
    for vector in vectors["workflow_cases"].as_array().unwrap() {
        let id = vector["id"].as_str().unwrap();
        assert!(seen.insert(id));
        let owner = format!("carrier-{id}");
        let queue = format!("carrier-{id}");
        for worker in [&owner, &format!("other-{id}")] {
            assert_eq!(request(&app, "POST", "/api/worker/register", registration(worker, &queue)).await.0, StatusCode::CREATED);
        }
        let ordinary = json!({"worker_id":owner,"task_queue":queue,"timeout_seconds":0});
        if vector["standalone_activity"] == true {
            let created = request(&app, "POST", "/api/activities", json!({"activity_id":format!("carried-{id}"),
                "activity_type":"activity","task_queue":queue,"input":envelope(Payload::Array(vec![]))})).await;
            assert_eq!(created.0, StatusCode::CREATED, "{}", created.1);
        } else {
            let created = request(&app, "POST", "/api/workflows", json!({"workflow_id":format!("carried-{id}"),
                "workflow_type":"echo","task_queue":queue,"input":envelope(Payload::Array(vec![]))})).await;
            assert_eq!(created.0, StatusCode::CREATED, "{}", created.1);
            let task = request(&app, "POST", "/api/worker/workflow-tasks/poll", ordinary.clone()).await.1["task"].clone();
            let done = finish_task(&app, &task, json!([{"type":"schedule_activity","activity_type":"activity","arguments":envelope(Payload::Array(vec![]))}])).await;
            assert_eq!(done.0, StatusCode::OK, "{}", done.1);
        }
        let task = request(&app, "POST", "/api/worker/activity-tasks/poll", ordinary).await.1["task"].clone();
        assert!(task.is_object());
        let mut body = json!({"lease_owner":owner,"activity_attempt_id":task["activity_attempt_id"],"result":envelope(Payload::Null)});
        let mut carried = vector["workflow_poll"].clone();
        if let Some(fields) = carried.as_object_mut() {
            fields.insert("worker_id".into(), if fields["worker_id"] == "owner" { json!(owner) } else { json!(format!("other-{id}")) });
            fields.insert("task_queue".into(), if fields["task_queue"] == "queue" { json!(queue) } else { json!("different") });
            body["workflow_poll"] = carried.clone();
        }
        let path = format!("/api/worker/activity-tasks/{}/complete", task["task_id"].as_str().unwrap());
        let complete = request(&app, "POST", &path, body.clone());
        let invalid = matches!(id, "workflow-missing-id" | "workflow-blank-id" | "workflow-validation-kind"
            | "workflow-unknown-field" | "workflow-laravel-blank-id");
        let done = if invalid {
            published_schemas::refusing("invalid carried workflow poll, which the server omits", complete).await
        } else {
            complete.await
        };
        assert_eq!(done.0, StatusCode::OK, "{id}: {}", done.1);
        assert_eq!(done.1["recorded"], true);
        assert_eq!(done.1["server_capabilities"]["activity_completion_workflow_poll"], true);
        match vector["expected_result"].as_str().unwrap() {
            "omitted" => assert!(done.1.get("workflow_poll").is_none(), "{id}: {}", done.1),
            "empty" => assert_eq!(done.1["workflow_poll"], json!({"leased":false})),
            "leased" => {
                assert_granted(&done.1["workflow_poll"]);
                let retry = request(&app, "POST", &path, body).await;
                assert_eq!(retry.0, StatusCode::CONFLICT, "{}", retry.1);
                assert_eq!(retry.1["reason"], "stale_attempt");
                assert_eq!(retry.1["recorded"], false);
                assert!(retry.1.get("workflow_poll").is_none());
                let first = request(&app, "POST", "/api/worker/workflow-tasks/poll", carried.clone()).await;
                assert_eq!(first.0, StatusCode::OK, "{}", first.1);
                assert_poll_replay(assert_granted(&done.1["workflow_poll"]), &first.1, "embedded workflow answer is the normal poll envelope");
                assert_eq!(first.1["task"]["task_id"], done.1["next_task_id"]);
                assert_eq!(first.1["task"]["task_kind"], "workflow");
                assert_eq!(first.1["task"]["workflow_task_attempt"], 1);
                if id == "workflow-paged" {
                    assert_eq!(first.1["task"]["history_events"].as_array().unwrap().len(), 1);
                    assert!(first.1["task"]["next_history_page_token"].is_string());
                }
                let replay = request(&app, "POST", "/api/worker/workflow-tasks/poll", carried).await;
                assert_eq!(replay.0, StatusCode::OK, "{}", replay.1);
                assert_poll_replay(&first.1, &replay.1, "workflow retry retains the original claim, history and lease fields");
            }
            unexpected => panic!("unknown vector result: {unexpected}"),
        }
    }
    assert_eq!(seen.len(), 11);
    runtime.close().await;
    drop(app);
    database.remove().await;
}

#[tokio::test]
async fn workflow_completion_vectors_deliver_at_most_one_kind_and_pin_omission() {
    let vectors: Value = serde_json::from_str(include_str!(
        "../../resources/platform-protocol-specs/carried-poll-v1-vectors.json"
    )).unwrap();
    assert_eq!(vectors["workflow_completion_capability"], "workflow_task_completion_workflow_poll");
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let mut seen = std::collections::BTreeSet::new();
    for vector in vectors["paired_cases"].as_array().unwrap() {
        let id = vector["id"].as_str().unwrap();
        assert!(seen.insert(id));
        let owner = format!("paired-{id}");
        let queue = format!("paired-{id}");
        for worker in [&owner, &format!("other-{id}")] {
            assert_eq!(request(&app, "POST", "/api/worker/register", registration(worker, &queue)).await.0, StatusCode::CREATED);
        }
        let start_on_queue = |name: &str| json!({"workflow_id":format!("{id}-{name}"),"workflow_type":"echo","task_queue":queue,"input":envelope(Payload::Array(vec![]))});
        assert_eq!(request(&app, "POST", "/api/workflows", start_on_queue("parent")).await.0, StatusCode::CREATED);
        let ordinary = json!({"worker_id":owner,"task_queue":queue,"timeout_seconds":0});
        let parent = request(&app, "POST", "/api/worker/workflow-tasks/poll", ordinary.clone()).await.1["task"].clone();
        let next = request(&app, "POST", "/api/workflows", start_on_queue("next")).await;
        assert_eq!(next.0, StatusCode::CREATED, "{}", next.1);
        let commands = if vector["schedule_activity"] == true {
            json!([{"type":"schedule_activity","activity_type":"activity","arguments":envelope(Payload::Array(vec![]))}])
        } else { json!([{"type":"record_side_effect","result":envelope(Payload::Null)}]) };
        let mut body = completion(&parent, commands);
        let mut activity = ordinary.clone();
        activity["poll_request_id"] = json!("original-paired-activity");
        let mut workflow = ordinary;
        workflow["poll_request_id"] = json!("original-paired-workflow");
        if vector["foreign"] == "activity" { activity["worker_id"] = json!(format!("other-{id}")); }
        if vector["foreign"] == "workflow" { workflow["worker_id"] = json!(format!("other-{id}")); }
        if vector["activity"] == true { body["activity_poll"] = activity.clone(); }
        body["workflow_poll"] = workflow.clone();
        let path = format!("/api/worker/workflow-tasks/{}/complete", parent["task_id"].as_str().unwrap());
        let done = request(&app, "POST", &path, body.clone()).await;
        assert_eq!(done.0, StatusCode::OK, "{id}: {}", done.1);
        assert_eq!(done.1["recorded"], true);
        assert_eq!(done.1["server_capabilities"]["workflow_task_completion_workflow_poll"], true);
        for (member, expected, poll) in [("activity_poll", &vector["expected_activity"], activity), ("workflow_poll", &vector["expected_workflow"], workflow)] {
            match expected.as_str().unwrap() {
                "omitted" => assert!(done.1.get(member).is_none(), "{id}: {member}: {}", done.1),
                "empty" => assert_eq!(done.1[member], json!({"leased":false})),
                "leased" => {
                    assert_granted(&done.1[member]);
                    let kind = if member == "activity_poll" { "activity" } else { "workflow" };
                    let replay = request(&app, "POST", &format!("/api/worker/{kind}-tasks/poll"), poll).await;
                    assert_eq!(replay.0, StatusCode::OK, "{}", replay.1);
                    assert_poll_replay(assert_granted(&done.1[member]), &replay.1, "paired carrier answer preserves every normal poll field");
                    assert_eq!(replay.1["task"]["lease_owner"], owner);
                    if kind == "workflow" { assert_eq!(replay.1["task"]["run_id"], next.1["run_id"]); }
                }
                unexpected => panic!("unknown paired vector result: {unexpected}"),
            }
        }
        let duplicate = request(&app, "POST", &path, body).await;
        assert_eq!(duplicate.0, StatusCode::OK, "{}", duplicate.1);
        assert_eq!(duplicate.1["recorded"], false);
        assert!(duplicate.1.get("activity_poll").is_none());
        assert!(duplicate.1.get("workflow_poll").is_none());
    }
    assert_eq!(seen.len(), 5);
    runtime.close().await;
    drop(app);
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn negotiated_turn_claims_require_registration_and_worker_version() {
    let database = TestDatabase::new().await;
    let stored = database.open().await.unwrap();
    let ordinary = router(stored.clone());
    let legacy = start(&ordinary, "before-turns").await;
    let opt_in = json!({"worker_id":"turn-aware","runtime":"go","task_queue":"test",
        "supported_workflow_types":["echo"],"supported_activity_types":[],"capability_manifest":{
            "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
            "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
            "workflow_task_turns":{"supported":true,"minimum_protocol_version":"1.24"}
        }});
    let (status, denied) = request_protocol(&ordinary, "POST", "/api/worker/register", opt_in.clone(), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{denied}");
    assert!(denied["server_capabilities"].get("workflow_task_turns").is_none());
    let (_, ordinary_info) = request(&ordinary, "GET", "/api/cluster/info", Value::Null).await;
    assert!(ordinary_info["worker_protocol"]["server_capabilities"].get("workflow_task_turns").is_none());

    let runtime = stored.with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["worker_protocol"]["server_capabilities"]["workflow_task_turns"], json!({"supported":true,"minimum_protocol_version":"1.24"}));
    let tracked = start(&app, "tracked-with-negotiation").await;
    register(&app, "legacy-worker", json!(["echo"]), json!([])).await;
    let legacy_task = poll(&app, "legacy-worker", "workflow").await;
    assert_eq!(legacy_task["run_id"], legacy["run_id"]);
    assert!(legacy_task.get("workflow_task_turn").is_none());
    assert_eq!(poll(&app, "legacy-worker", "workflow").await, Value::Null);
    let (status, refused) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"legacy-worker","task_queue":"test","timeout_seconds":0}), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{refused}");
    assert_eq!(refused["task"], Value::Null);

    let (status, supported) = request_protocol(&app, "POST", "/api/worker/register", opt_in, "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{supported}");
    assert_eq!(supported["server_capabilities"]["workflow_task_turns"], json!({"supported":true,"minimum_protocol_version":"1.24"}));
    assert_eq!(poll(&app, "turn-aware", "workflow").await, Value::Null);
    let poll_request = json!({"worker_id":"turn-aware","task_queue":"test","timeout_seconds":0,"history_page_size":1,"poll_request_id":"turn-aware-claim"});
    let (status, answer) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll", poll_request.clone(), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let task = &answer["task"];
    assert_eq!(task["run_id"], tracked["run_id"]);
    assert_eq!(task["workflow_task_turn"], json!({"turn_sequence":1,"history_start_sequence":2,"history_end_sequence":null}));
    assert_eq!(task["workflow_task_turns"], json!([task["workflow_task_turn"]]));
    assert!(task["next_history_page_token"].is_string());

    let (status, refused) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll", poll_request.clone(), "1.20").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "workflow_task_turns_required");
    let (status, exact) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll", poll_request, "1.24").await;
    assert_eq!(status, StatusCode::OK, "{exact}");
    assert_eq!(&exact["task"], task);

    let path = format!("/api/worker/workflow-tasks/{}/history", task["task_id"].as_str().unwrap());
    let history = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"next_history_page_token":task["next_history_page_token"]});
    let (status, refused) = request_protocol(&app, "POST", &path, history.clone(), "1.20").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "workflow_task_turns_required");
    let (status, page) = request_protocol(&app, "POST", &path, history, "1.24").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["task_id"], task["task_id"]);
    assert_eq!(page["history_events"][0]["sequence"], 2);
    assert_eq!(page["workflow_task_turns"], json!([]));
    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn staged_patch_claims_freeze_readiness_and_recheck_it_before_writing() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    let patch_field = "staged_workflow_patch_state";
    let capability = "staged_workflow_patches";
    let descriptor = json!({"supported":true,"minimum_protocol_version":"1.24"});
    let (_, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(info["worker_protocol"]["server_capabilities"][capability], descriptor);
    let mut ready = registration("staged", "test");
    ready["runtime"] = json!("go");
    ready["capabilities"] = json!(["cooperative_cancellation"]);
    ready["capability_manifest"] = json!({
        "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
        "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
        "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
        "workflow_task_turns":descriptor,
        "staged_workflow_patches":descriptor,
    });
    for ids in [Value::Null, json!(["rate", "rate"]), json!([" rate"])] {
        ready["supported_patch_ids"] = ids;
        let (status, response) = published_schemas::refusing("invalid supported_patch_ids vector",
            request_protocol(&app, "POST", "/api/worker/register", ready.clone(), "1.20")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
        assert_eq!(response["reason"], "invalid_supported_patch_ids", "{response}");
    }
    ready["supported_patch_ids"] = json!(["rate"]);
    let (status, response) = request_protocol(&app, "POST", "/api/worker/register", ready, "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    assert_eq!(response["server_capabilities"][capability], descriptor);

    let mut activity = registration("activity-only", "test");
    activity["max_concurrent_workflow_tasks"] = json!(0);
    let (status, response) = request(&app, "POST", "/api/worker/register", activity).await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    assert!(response["server_capabilities"].get(capability).is_none());

    database.execute(r#"INSERT INTO dw_staged_workflow_patches(namespace,task_queue,patches) VALUES('default','test','{"rate":false}')"#).await;
    let run = start(&app, "before-staged-activation").await;
    let poll_path = "/api/worker/workflow-tasks/poll";
    let mut poll = json!({"worker_id":"staged","task_queue":"test","timeout_seconds":0,"poll_request_id":"before-activation"});
    let (status, first) = request_protocol(&app, "POST", poll_path, poll.clone(), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let task = &first["task"];
    assert_eq!(task["run_id"], run["run_id"]);
    assert_eq!(task[patch_field], json!({"turn_sequence":1,"states":{"rate":"inactive"}}));
    assert!(task["workflow_task_turn"].get(patch_field).is_none());

    database.execute(r#"UPDATE dw_staged_workflow_patches SET patches='{"rate":true}' WHERE namespace='default' AND task_queue='test'"#).await;
    let (status, exact) = request_protocol(&app, "POST", poll_path, poll.clone(), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{exact}");
    assert_eq!(&exact["task"], task);
    let path = format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap());
    let failed = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
        "failure":{"type":"RuntimeException","message":"retry this fixture"}});
    let (status, response) = request_protocol(&app, "POST", &path, failed, "1.24").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    poll["poll_request_id"] = json!("after-activation");
    poll["timeout_seconds"] = json!(2);
    let (status, replacement) = request_protocol(&app, "POST", poll_path, poll.clone(), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{replacement}");
    let replacement = &replacement["task"];
    assert_eq!((&replacement["task_id"], &response["next_task_id"]), (&task["task_id"], &task["task_id"]));
    assert_eq!(replacement[patch_field], task[patch_field]);

    register(&app, "late-worker", json!(["echo"]), json!([])).await;
    let prefix = format!("/api/worker/workflow-tasks/{}", replacement["task_id"].as_str().unwrap());
    let marker = json!({"type":"record_version_marker","change_id":"rate","version":-1,"min_supported":-1,"max_supported":1});
    let side_effect = json!({"type":"record_side_effect","result":envelope(Payload::Long(7))});
    let commands = json!([side_effect, marker]);
    let mut checkpoint = completion(replacement, commands.clone());
    checkpoint["checkpoint_id"] = json!("first-decision");
    checkpoint["start_sequence"] = json!(1);
    let mut finish = completion(replacement, commands);
    finish["commands"].as_array_mut().unwrap().push(json!({"type":"complete_workflow","result":envelope(Payload::Long(7))}));
    let history_before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    for (operation, body) in [("cancellation-scopes/checkpoint", &checkpoint), ("complete", &finish)] {
        let (status, response) = request_protocol(&app, "POST", &format!("{prefix}/{operation}"), body.clone(), "1.24").await;
        assert_eq!(status, StatusCode::CONFLICT, "{response}");
        assert_eq!(response["reason"], "staged_workflow_patch_unready");
        assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, history_before);
    }
    let blocked_run = start(&app, "after-activation-with-legacy-poller").await;
    poll["poll_request_id"] = json!("unready-claim");
    let (status, blocked) = request_protocol(&app, "POST", poll_path, poll.clone(), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{blocked}");
    assert_eq!(blocked["task"]["run_id"], blocked_run["run_id"]);
    assert_eq!(blocked["task"][patch_field], json!({"turn_sequence":1,"states":{"rate":"unready"}}));

    database.execute("UPDATE workflow_worker_registrations SET last_heartbeat_at='2000-01-01 00:00:00' WHERE worker_id='late-worker'").await;
    let mut changed = checkpoint.clone();
    changed["commands"][1]["version"] = json!(1);
    let path = format!("{prefix}/cancellation-scopes/checkpoint");
    let (status, refused) = request_protocol(&app, "POST", &path, changed, "1.24").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "staged_workflow_patch_marker_mismatch");
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, history_before);
    let (status, accepted) = request_protocol(&app, "POST", &path, checkpoint, "1.24").await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    assert_eq!(accepted["next_sequence"], 3);

    let new = start(&app, "after-activation").await;
    poll["poll_request_id"] = json!("active-claim");
    let (status, active) = request_protocol(&app, "POST", poll_path, poll, "1.24").await;
    assert_eq!(status, StatusCode::OK, "{active}");
    assert_eq!(active["task"]["run_id"], new["run_id"]);
    assert_eq!(active["task"][patch_field], json!({"turn_sequence":1,"states":{"rate":"active"}}));
    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn an_operator_activates_a_staged_patch_once_for_the_live_workflow_cohort() {
    let database = TestDatabase::new().await;
    let configure = |runtime: Runtime| runtime.with_workflow_turn_rollout().with_role_tokens(
        Some("patch-worker".into()), Some("patch-operator".into()), Some("patch-admin".into()),
    );
    let runtime = configure(database.open().await.unwrap());
    let peer = configure(database.open().await.unwrap());
    let app = router(runtime.clone());
    let other = router(peer.clone());
    let replay_only = router(runtime.clone().with_workflow_turn_replay());
    let base = "/api/task-queues/test/staged-workflow-patches";
    let activate = "/api/task-queues/test/staged-workflow-patches/activate";
    let control = async |app: &Router, role: &str, service: &str, method: &str, path: &str, body: Value| {
        let (status, _, body) = admission::admission_http(app, method, path, false, Some(role), Some("2"), Some(service), body).await;
        (status, body)
    };
    let worker = async |path: &str, body: Value, version: &str| {
        let (status, _, body) = admission::admission_http(&app, "POST", path, true, Some("patch-worker"), Some(version), Some("default"), body).await;
        (status, body)
    };
    let start_run = async |name: &str| {
        let (status, started) = control(&app, "patch-operator", "default", "POST", "/api/workflows",
            json!({"workflow_id":name,"workflow_type":"echo","task_queue":"test","input":envelope(Payload::Array(vec![]))})).await;
        assert_eq!(status, StatusCode::CREATED, "{started}");
        started
    };
    let poll_for = |name: &str, request_id: &str| json!({"worker_id":name,"task_queue":"test","timeout_seconds":0,"poll_request_id":request_id});
    let poll_path = "/api/worker/workflow-tasks/poll";
    let patch = json!({"change_id":"rate"});
    let forged_label = json!({"change_id":"rate","staged":{"actor":{"id":"untrusted-input"}}});
    let (status, denied) = control(&app, "patch-worker", "default", "POST", base, patch.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    let anonymous = router(runtime.clone().with_auth_options(true, false));
    let (status, denied) = control(&anonymous, "patch-operator", "default", "POST", base, patch.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    assert_eq!(denied["reason"], "staged_workflow_patch_requires_operator_identity");
    let (status, missing) = control(&app, "patch-operator", "default", "POST", activate, patch.clone()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    for path in [base, activate] {
        let (status, refused) = control(&replay_only, "patch-operator", "default", "POST", path, patch.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["reason"], "workflow_turn_enrollment_disabled");
    }
    let (status, stage) = control(&app, "patch-operator", "default", "POST", base, forged_label).await;
    assert_eq!(status, StatusCode::OK, "{stage}");
    assert_eq!(stage["outcome"], "staged");
    assert_eq!(stage["patch"]["state"], "unready");
    assert_eq!(stage["patch"]["staged"]["actor"], json!({"type":"auth:token","id":"role:operator","label":"Operator"}));
    assert!(stage["patch"]["activation"].is_null());
    let (status, refused) = control(&app, "patch-operator", "default", "POST", activate, patch.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "staged_workflow_patch_unready");

    let staged = |name, ids: Value| {
        let mut body = registration(name, "test");
        body["capability_manifest"] = json!({
            "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
            "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
            "workflow_task_turns":{"supported":true,"minimum_protocol_version":"1.24"},
            "staged_workflow_patches":{"supported":true,"minimum_protocol_version":"1.24"},
        });
        body["supported_patch_ids"] = ids;
        body
    };
    let mut activity_only = registration("activity-only", "test");
    activity_only["supported_workflow_types"] = json!([]);
    let mut no_slots = staged("no-slots", json!([]));
    no_slots["max_concurrent_workflow_tasks"] = json!(0);
    for body in [registration("older", "test"), staged("compatible", json!(["rate"])), activity_only, no_slots] {
        let (status, registered) = worker("/api/worker/register", body, "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{registered}");
    }
    let (status, refused) = control(&other, "patch-operator", "default", "POST", activate, patch.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");

    for (name, version) in [("older", "1.20"), ("compatible", "1.24")] {
        let started = start_run(&format!("mixed-{name}")).await;
        let (status, claimed) = worker(poll_path, poll_for(name, &format!("mixed-{name}")), version).await;
        assert_eq!(status, StatusCode::OK, "{claimed}");
        let task = &claimed["task"];
        assert_eq!(task["run_id"], started["run_id"], "{claimed}");
        assert!(task.get("workflow_task_turn").is_none());
        assert!(task.get("staged_workflow_patch_state").is_none());
        let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
        let (status, receipt) = worker(&path, completion(task, json!([
            {"type":"complete_workflow","result":envelope(Payload::Long(0))}
        ])), version).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["run_status"], "completed");
    }
    database.execute("UPDATE workflow_worker_registrations SET last_heartbeat_at='2001-01-01 00:00:00' WHERE worker_id='older'").await;

    let start = start_run("staged-before").await;
    let (status, none) = worker(poll_path, poll_for("no-slots", "disabled-workflow-poller"), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{none}");
    assert!(none["task"].is_null());
    let before = poll_for("compatible", "before-activation");
    let (status, claimed) = worker(poll_path, before.clone(), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    assert_eq!(claimed["task"]["run_id"], start["run_id"]);
    assert_eq!(claimed["task"]["staged_workflow_patch_state"]["states"]["rate"], "inactive");
    let ((s1, answer1), (s2, answer2)) = tokio::join!(
        control(&app, "patch-operator", "default", "POST", activate, patch.clone()),
        control(&other, "patch-admin", "default", "POST", activate, patch.clone())
    );
    assert_eq!((s1, s2), (StatusCode::OK, StatusCode::OK), "{answer1} {answer2}");
    let (winner, duplicate, actor) = if answer1["outcome"] == "activated" {
        (&answer1, &answer2, "role:operator")
    } else {
        (&answer2, &answer1, "role:admin")
    };
    assert_eq!(winner["outcome"], "activated");
    assert_eq!(duplicate["outcome"], "already_active");
    assert_eq!(winner["patch"], duplicate["patch"]);
    assert_eq!(winner["patch"]["activation"]["actor"]["id"], actor);
    assert_eq!(winner["patch"]["staged"], stage["patch"]["staged"]);
    let (status, duplicate_stage) = control(&other, "patch-admin", "default", "POST", base, patch.clone()).await;
    assert_eq!(status, StatusCode::OK, "{duplicate_stage}");
    assert_eq!(duplicate_stage["outcome"], "already_staged");
    assert_eq!(duplicate_stage["patch"], winner["patch"]);
    let (_, retried) = worker(poll_path, before, "1.24").await;
    assert_eq!(claimed["task"], retried["task"]);
    let before_task = &claimed["task"];
    let path = format!("/api/worker/workflow-tasks/{}/complete", before_task["task_id"].as_str().unwrap());
    let (status, _, completed) = admission::admission_http(&replay_only, "POST", &path, true, Some("patch-worker"), Some("1.24"),
        Some("default"), completion(before_task, json!([
        {"type":"record_version_marker","change_id":"rate","version":-1,"min_supported":-1,"max_supported":1},
        {"type":"complete_workflow","result":envelope(Payload::Long(1))}
    ]))).await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed["run_status"], "completed");

    let (status, replay_start) = control(&replay_only, "patch-operator", "default", "POST", "/api/workflows",
        json!({"workflow_id":"started-with-enrollment-disabled","workflow_type":"echo","task_queue":"test",
            "input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{replay_start}");
    let (status, legacy_claim) = worker(poll_path, poll_for("compatible", "enrollment-disabled"), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{legacy_claim}");
    let legacy_task = &legacy_claim["task"];
    assert_eq!(legacy_task["run_id"], replay_start["run_id"], "{legacy_claim}");
    assert!(legacy_task.get("workflow_task_turn").is_none());
    let path = format!("/api/worker/workflow-tasks/{}/complete", legacy_task["task_id"].as_str().unwrap());
    let (status, receipt) = worker(&path, completion(legacy_task,
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(0))}])), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{receipt}");

    let start = start_run("staged-after").await;
    let (_, fresh) = worker(poll_path, poll_for("compatible", "after-activation"), "1.24").await;
    assert_eq!(fresh["task"]["run_id"], start["run_id"]);
    assert_eq!(fresh["task"]["staged_workflow_patch_state"]["states"]["rate"], "active");
    let tracked = start_run("enrolled-before-rejoin").await;
    let (status, heartbeat) = worker("/api/worker/heartbeat", json!({"worker_id":"older"}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{heartbeat}");
    let (status, state) = control(&other, "patch-admin", "default", "GET", base, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{state}");
    let patch_state = &state["patches"][0];
    assert_eq!(patch_state["state"], "unready");
    assert_eq!(patch_state["active"], true);
    assert_eq!(patch_state["activation"], winner["patch"]["activation"]);

    let legacy = start_run("started-after-rejoin").await;
    let (status, ordinary) = worker(poll_path, poll_for("older", "after-rejoin"), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{ordinary}");
    assert_eq!(ordinary["task"]["run_id"], legacy["run_id"], "{ordinary}");
    assert!(ordinary["task"].get("workflow_task_turn").is_none());
    let (_, excluded) = worker(poll_path, poll_for("older", "after-ordinary"), "1.20").await;
    assert!(excluded["task"].is_null(), "{excluded}");
    let (status, qualified) = worker(poll_path, poll_for("compatible", "tracked-after-rejoin"), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{qualified}");
    assert_eq!(qualified["task"]["run_id"], tracked["run_id"], "{qualified}");
    assert_eq!(qualified["task"]["staged_workflow_patch_state"]["states"]["rate"], "unready");

    let namespace = json!({"name":"patch-tenant"});
    for recreated in [false, true] {
        let (status, created) = control(&app, "patch-admin", "default", "POST", "/api/namespaces", namespace.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let (status, state) = control(&other, "patch-operator", "patch-tenant", "GET", base, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{state}");
        assert_eq!(state["patches"], json!([]));
        if !recreated {
            let (status, staged) = control(&app, "patch-operator", "patch-tenant", "POST", base, patch.clone()).await;
            assert_eq!(status, StatusCode::OK, "{staged}");
            assert_eq!(staged["patch"]["active"], false);
            let (status, deleted) = control(&app, "patch-admin", "default", "DELETE", "/api/namespaces/patch-tenant", Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{deleted}");
        }
    }
    drop(anonymous);
    drop(replay_only);
    drop(other);
    drop(app);
    peer.close().await;
    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn portable_history_restores_the_open_turn_and_recorded_patch() {
    let source_db = TestDatabase::new().await;
    let target_db = TestDatabase::new().await;
    let source_runtime = source_db.open().await.unwrap().with_workflow_turn_negotiation();
    let target_runtime = target_db.open().await.unwrap().with_workflow_turn_negotiation();
    let source = router(source_runtime.clone());
    let target = router(target_runtime.clone());
    let register = async |app: &Router, name: &str, ids: Value| {
        let mut body = registration(name, "test");
        body["capability_manifest"] = json!({
            "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
            "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
            "workflow_task_turns":{"supported":true,"minimum_protocol_version":"1.24"},
            "staged_workflow_patches":{"supported":true,"minimum_protocol_version":"1.24"},
        });
        body["supported_patch_ids"] = ids;
        let (status, body) = request_protocol(app, "POST", "/api/worker/register", body, "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "portable worker registration");
        assert_eq!(body["protocol_version"], "1.24");
    };
    let activate = async |app: &Router, change_id: &str| {
        let change = json!({"change_id":change_id});
        let (status, staged) = request(app, "POST", "/api/task-queues/test/staged-workflow-patches", change.clone()).await;
        assert_eq!(status, StatusCode::OK, "{staged}");
        let (status, activated) = request(app, "POST", "/api/task-queues/test/staged-workflow-patches/activate", change).await;
        assert_eq!(status, StatusCode::OK, "{activated}");
        assert_eq!(activated["outcome"], "activated");
    };
    let claim = async |app: &Router, worker: &str, request_id: &str, timeout| {
        let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id":worker,"task_queue":"test","timeout_seconds":timeout,"poll_request_id":request_id}), "1.24").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["task"].clone()
    };
    let finish = async |app: &Router, task: &Value, commands| {
        let route = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
        let (status, body) = request_protocol(app, "POST", &route, completion(task, commands), "1.24").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["recorded"], true);
    };
    let milestone = |id: &str| json!({"type":"record_version_marker","change_id":id,"version":1,"min_supported":-1,"max_supported":1});
    let export = async |app: &Router, route: &str| {
        let (status, body) = request(app, "GET", route, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["schema_version"], 3);
        body
    };
    let ids = json!(["rate", "tail"]);
    register(&source, "portable-source", ids.clone()).await;
    activate(&source, "rate").await;
    activate(&source, "tail").await;
    let started = start(&source, "portable-turn-run").await;
    let run_id = started["run_id"].as_str().unwrap();
    let export_path = format!("/api/workflows/portable-turn-run/runs/{run_id}/history/export?schema_version=3");
    let first = claim(&source, "portable-source", "portable-initial", 0).await;
    finish(&source, &first, json!([milestone("rate"),{"type":"start_timer","delay_seconds":0}])).await;
    let second = claim(&source, "portable-source", "portable-first-timer", 2).await;
    let applied_input = second["workflow_task_pending_input"].clone();
    assert!(applied_input.is_object());
    finish(&source, &second, json!([{"type":"start_timer","delay_seconds":0}])).await;
    let open = claim(&source, "portable-source", "portable-second-timer", 2).await;
    assert_eq!(open["workflow_task_turn"]["turn_sequence"], 3);
    let leased_export = export(&source, &export_path).await;
    let import_path = "/api/workflows/import/history";
    let (status, refused) = request(&target, "POST", import_path, json!({"bundle":leased_export})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    workflow_import_fences::refused(&refused, "tasks.leased_task_present", "released before import");

    // Normal registration replacement releases the attempt while retaining
    // its logical writer and original cutoff.
    register(&source, "portable-source", ids.clone()).await;
    let bundle = export(&source, &export_path).await;
    assert_eq!(bundle["workflow_task_open_turn"]["workflow_task_id"], open["task_id"]);
    assert_eq!(bundle["workflow_task_open_turn"]["staged_patch_states"]["tail"], "active");
    assert_eq!(bundle["workflow_task_turn_inputs"], json!([applied_input]));
    for task in bundle["tasks"].as_array().unwrap() {
        assert!(task["payload"].get("_server_workflow_turn_history_cursor_key").is_none());
    }
    let mut incorrect = bundle.clone();
    incorrect["workflow_task_turns"][1]["turn_sequence"] = json!(9);
    workflow_import_fences::with_integrity(&mut incorrect);
    let (status, refused) = request(&target, "POST", import_path, json!({"bundle":incorrect,"dry_run":true})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    workflow_import_fences::refused(&refused, "turns.invalid_records", "consecutive ordinals");
    let (status, dry_run) = request(&target, "POST", import_path, json!({"bundle":bundle,"dry_run":true})).await;
    assert_eq!((status, dry_run["status"].as_str()), (StatusCode::OK, Some("dry_run")), "{dry_run}");
    let (status, imported) = request(&target, "POST", import_path, json!({"bundle":bundle})).await;
    assert_eq!((status, imported["status"].as_str()), (StatusCode::CREATED, Some("imported")), "{imported}");
    let (_, duplicate) = request(&target, "POST", import_path, json!({"bundle":bundle})).await;
    assert_eq!(duplicate["status"], "already_imported");

    register(&target, "portable-target", json!(["tail"])).await;
    assert!(claim(&target, "portable-target", "without-recorded-patch", 0).await.is_null());
    register(&target, "portable-target", json!(["rate"])).await;
    assert!(claim(&target, "portable-target", "without-frozen-decision", 0).await.is_null());
    register(&target, "portable-target", ids).await;
    activate(&target, "tail").await;
    let resumed = claim(&target, "portable-target", "portable-resume", 0).await;
    assert_eq!(resumed["task_id"], open["task_id"]);
    assert_eq!(resumed["workflow_task_attempt"], 2);
    assert_eq!(resumed["workflow_task_turn"], open["workflow_task_turn"]);
    assert_eq!(resumed["workflow_task_pending_input"], open["workflow_task_pending_input"]);
    assert_eq!(resumed["workflow_task_turn_inputs"], json!([applied_input]));
    assert_eq!(resumed["staged_workflow_patch_state"], open["staged_workflow_patch_state"]);
    finish(&target, &resumed, json!([milestone("tail"),{"type":"complete_workflow","result":envelope(Payload::Long(7))}])).await;
    let finished = export(&target, &export_path).await;
    assert_eq!(finished["history_complete"], true);
    assert_eq!(finished["workflow_task_turns"].as_array().unwrap().len(), 3);
    assert!(finished.get("workflow_task_open_turn").is_none());
    assert_eq!(finished["workflow_task_turn_inputs"], json!([applied_input, resumed["workflow_task_pending_input"]]));
    let markers: Vec<_> = finished["history_events"].as_array().unwrap().iter().filter(|event| event["type"] == "VersionMarkerRecorded")
        .map(|event| (&event["payload"]["change_id"], &event["payload"]["staged_workflow_patch"])).collect();
    assert_eq!(markers, [(&json!("rate"), &json!(true)), (&json!("tail"), &json!(true))]);
    drop(target);
    drop(source);
    target_runtime.close().await;
    source_runtime.close().await;
    target_db.remove().await;
    source_db.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn activity_completion_carriers_negotiate_tracked_workflow_claims() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    let worker = "negotiated-carrier";
    let mut registration = registration(worker, "test");
    registration["capability_manifest"] = json!({
        "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
        "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
        "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
        "workflow_task_turns":{"supported":true,"minimum_protocol_version":"1.24"}
    });
    let (status, registered) = request_protocol(&app, "POST", "/api/worker/register", registration, "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    assert_eq!(registered["protocol_version"], "1.24");
    let first = start(&app, "tracked-carrier-first").await;
    let initial_request = json!({"worker_id":worker,"task_queue":"test","timeout_seconds":0,"poll_request_id":"carrier-original"});
    let (status, initial) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll", initial_request.clone(), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{initial}");
    assert_eq!(initial["task"]["run_id"], first["run_id"]);
    assert_eq!(initial["task"]["workflow_task_turn"]["turn_sequence"], 1);
    let second = start(&app, "tracked-carrier-second").await;

    for (version, id, poll_request_id) in [("1.20", "older-activity", "carrier-original"), ("1.24", "newer-activity", "carrier-next")] {
        let (status, created) = request(&app, "POST", "/api/activities", json!({"activity_id":id,
            "activity_type":"activity","task_queue":"test","input":envelope(Payload::Array(vec![]))})).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let task = poll(&app, worker, "activity").await;
        let mut carrier = initial_request.clone();
        carrier["poll_request_id"] = json!(poll_request_id);
        let path = format!("/api/worker/activity-tasks/{}/complete", task["task_id"].as_str().unwrap());
        let (status, done) = request_protocol(&app, "POST", &path, json!({"lease_owner":worker,
            "activity_attempt_id":task["activity_attempt_id"],"result":envelope(Payload::Null),"workflow_poll":carrier}), version).await;
        assert_eq!(status, StatusCode::OK, "{done}");
        assert_eq!(done["recorded"], true, "{done}");
        let (status, exact) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll", carrier, "1.24").await;
        assert_eq!(status, StatusCode::OK, "{exact}");
        if version == "1.20" {
            assert!(done.get("workflow_poll").is_none(), "{done}");
            assert_eq!(exact["task"], initial["task"]);
        } else {
            let carried = &assert_granted(&done["workflow_poll"])["task"];
            assert_eq!(carried["run_id"], second["run_id"]);
            assert_eq!(carried["workflow_task_turn"]["turn_sequence"], 1);
            assert_eq!(carried, &exact["task"]);
        }
    }
    drop(app);
    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn a_committed_staged_marker_routes_workflow_claims_to_a_compatible_worker() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    let registration = |worker: &str, ids| {
        let mut offer = registration(worker, "test");
        offer["capabilities"] = json!(["query_tasks"]);
        offer["capability_manifest"] = json!({
            "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
            "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
            "workflow_task_turns":{"supported":true,"minimum_protocol_version":"1.24"},
            "staged_workflow_patches":{"supported":true,"minimum_protocol_version":"1.24"},
        });
        offer["supported_patch_ids"] = ids;
        offer
    };
    let register_path = "/api/worker/register";
    let (status, capable) = request_protocol(&app, "POST", register_path, registration("capable", json!(["rate"])), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{capable}");
    database.execute(r#"INSERT INTO dw_staged_workflow_patches(namespace,task_queue,patches) VALUES('default','test','{"rate":true}')"#).await;
    let marked = start(&app, "marked-rate").await;
    let scoped_poll = |worker: &str, request_id: &str| json!({
        "worker_id":worker,"task_queue":"test","timeout_seconds":0,"poll_request_id":request_id,
    });
    let poll_path = "/api/worker/workflow-tasks/poll";
    let (status, first) = request_protocol(&app, "POST", poll_path, scoped_poll("capable", "first"), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let first = &first["task"];
    assert_eq!(first["staged_workflow_patch_state"]["states"]["rate"], "active");
    let marker = json!({"type":"record_version_marker","change_id":"rate","version":1,"min_supported":-1,"max_supported":1});
    let prefix = |task: &Value| format!("/api/worker/workflow-tasks/{}", task["task_id"].as_str().unwrap());
    let (status, completed) = request_protocol(&app, "POST", &format!("{}/complete", prefix(first)), completion(first, json!([marker, {
        "type":"schedule_activity","activity_type":"activity","arguments":envelope(Payload::Array(vec![])),
    }])), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed["recorded"], true);

    drop(app);
    runtime.close().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    let (status, old) = request_protocol(&app, "POST", register_path, registration("without-rate", json!([])), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{old}");
    // Model an existing sticky hint or an affinity carried into this session.
    let sticky_until = chrono::Utc::now() + chrono::Duration::minutes(5);
    database.execute(sqlx::AssertSqlSafe(format!(
        "UPDATE workflow_runs SET sticky_worker_id='without-rate',sticky_until='{}'",
        sticky_until.format("%Y-%m-%d %H:%M:%S"),
    ))).await;
    // Exercise replay from the recorded decision after dropping the test's rollout setting.
    database.execute("DELETE FROM dw_staged_workflow_patches WHERE namespace='default' AND task_queue='test'").await;
    let activity = poll(&app, "without-rate", "activity").await;
    assert_eq!(activity["run_id"], marked["run_id"]);
    let (status, advance) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()), json!({
        "lease_owner":"without-rate","activity_attempt_id":activity["activity_attempt_id"],"result":envelope(Payload::Long(7)),
        "workflow_poll":scoped_poll("without-rate", "carried-without-rate"),
    }), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{advance}");
    assert_eq!(advance["recorded"], true);
    assert_eq!(advance["workflow_poll"]["leased"], false, "{advance}");
    let (status, empty) = request_protocol(&app, "POST", poll_path, scoped_poll("without-rate", "only-marked"), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{empty}");
    assert_eq!(empty["task"], Value::Null);

    let other = start(&app, "ordinary-rate").await;
    let (status, eligible) = request_protocol(&app, "POST", poll_path, scoped_poll("without-rate", "with-ordinary"), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{eligible}");
    assert_eq!(eligible["task"]["run_id"], other["run_id"]);
    let (status, eligible) = request_protocol(&app, "POST", poll_path, scoped_poll("capable", "with-rate"), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{eligible}");
    let resume = &eligible["task"];
    assert_eq!(resume["run_id"], marked["run_id"]);
    assert_eq!(resume["sticky_replay_mode"], "forced_cold_replay");
    let changes: Vec<_> = resume["history_events"].as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "VersionMarkerRecorded").collect();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["payload"]["staged_workflow_patch"], true);
    assert_eq!(changes[0]["payload"]["version"], 1);
    let cut = run_history(&app, &marked["workflow_id"], &marked["run_id"]).await;
    let path = format!("{}/complete", prefix(resume));
    let finish = json!({"type":"complete_workflow","result":envelope(Payload::Long(7))});
    let (status, refused) = request_protocol(&app, "POST", &path, completion(resume, json!([marker, finish])), "1.24").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "staged_workflow_patch_already_recorded");
    assert_eq!(run_history(&app, &marked["workflow_id"], &marked["run_id"]).await, cut);

    let release_path = format!("{}/fail", prefix(resume));
    let release = json!({"lease_owner":resume["lease_owner"], "workflow_task_attempt":resume["workflow_task_attempt"],
        "registration_token":capable["registration_token"],"failure":{
            "type":"worker_incompatibility","message":"Worker lacks support for this patch.",
            "reason":"unsupported_workflow_patch","change_id":"rate","recorded_version":1,
        }});
    let mut wrong_marker = release.clone();
    wrong_marker["failure"]["recorded_version"] = json!(-1);
    let (status, refusal) = request_protocol(&app, "POST", &release_path, wrong_marker, "1.24").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(refusal["reason"], "staged_workflow_patch_release_marker_mismatch");
    let (status, released) = request_protocol(&app, "POST", &release_path, release.clone(), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert_eq!(released["outcome"], "released");
    assert_eq!(released["task_id"], resume["task_id"]);
    assert_eq!(released["run_id"], marked["run_id"]);
    assert_eq!(released["recorded"], true);
    let (status, duplicate) = request_protocol(&app, "POST", &release_path, release.clone(), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{duplicate}");
    assert_eq!(duplicate, released);
    assert_eq!(run_history(&app, &marked["workflow_id"], &marked["run_id"]).await, cut);
    const PENDING_RELEASE: &str = "SELECT status,last_error FROM workflow_tasks WHERE last_error='unsupported_workflow_patch'";
    assert_eq!(text_rows(&database, PENDING_RELEASE, PENDING_RELEASE, PENDING_RELEASE).await,
        [("ready".into(), "unsupported_workflow_patch".into())]);
    let (status, expired) = request_protocol(&app, "POST", poll_path, scoped_poll("capable", "with-rate"), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{expired}");
    assert_eq!(expired["task"], Value::Null);
    let (status, excluded) = request_protocol(&app, "POST", poll_path, scoped_poll("capable", "after-release"), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{excluded}");
    assert_eq!(excluded["task"], Value::Null);

    let (status, standby) = request_protocol(&app, "POST", register_path, registration("standby", json!(["rate"])), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "compatible standby registration");
    let (status, offered) = request_protocol(&app, "POST", poll_path, scoped_poll("standby", "released-work"), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{offered}");
    let offered = &offered["task"];
    assert_eq!(offered["task_id"], resume["task_id"]);
    assert_eq!(offered["workflow_task_turn"], resume["workflow_task_turn"]);
    assert_eq!(offered["workflow_task_pending_input"], resume["workflow_task_pending_input"]);
    assert_eq!(offered["workflow_task_attempt"], 2);
    let mut second_release = release.clone();
    second_release["lease_owner"] = json!("standby");
    second_release["registration_token"] = standby["registration_token"].clone();
    second_release["workflow_task_attempt"] = offered["workflow_task_attempt"].clone();
    let (status, released) = request_protocol(&app, "POST", &release_path, second_release, "1.24").await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert_eq!(released["outcome"], "released");
    let (status, excluded) = request_protocol(&app, "POST", poll_path, scoped_poll("capable", "after-other-release"), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{excluded}");
    assert_eq!(excluded["task"], Value::Null);
    let (status, replacement) = request_protocol(&app, "POST", register_path, registration("capable", json!(["rate"])), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "replacement registration");
    assert_ne!(replacement["registration_token"], capable["registration_token"]);
    let (status, reassigned) = request_protocol(&app, "POST", poll_path, scoped_poll("capable", "reassigned"), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{reassigned}");
    let reassigned = &reassigned["task"];
    assert_eq!(reassigned["task_id"], resume["task_id"]);
    assert_eq!(reassigned["workflow_task_attempt"], 3);
    let (status, stale) = request_protocol(&app, "POST", &release_path, release, "1.24").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(stale["reason"], "worker_registration_lost_authority");
    assert_eq!(run_history(&app, &marked["workflow_id"], &marked["run_id"]).await, cut);

    let (status, finished) = request_protocol(&app, "POST", &path, completion(reassigned, json!([finish])), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{finished}");
    assert_eq!(finished["run_status"], "completed");

    query_worker(&app, "legacy-marker-query").await;
    let caller = app.clone();
    let waiting = tokio::spawn(async move {
        request(&caller, "POST", "/api/workflows/marked-rate/query/state",
            json!({"input":envelope(Payload::Array(vec![]))})).await
    });
    let query = await_query(&app, "capable").await;
    assert_eq!(query["run_id"], marked["run_id"]);
    assert_eq!(query["workflow_task_turns"][1]["history_end_sequence"], query["last_history_sequence"]);
    assert_eq!(query["workflow_task_turn_inputs"].as_array().unwrap().len(), 1);
    let query_path = format!("/api/worker/query-tasks/{}", query["query_task_id"].as_str().unwrap());
    let refusal = json!({"lease_owner":query["lease_owner"],"query_task_attempt":query["query_task_attempt"],
        "registration_token":replacement["registration_token"],"failure":{
            "type":"worker_incompatibility","message":"Worker lacks support for this patch.",
            "reason":"unsupported_workflow_patch","change_id":"rate","recorded_version":1,
        }});
    let (status, released_query) = request_protocol(&app, "POST", &format!("{query_path}/fail"), refusal, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{released_query}");
    assert_eq!(released_query["outcome"], "released");
    assert!(!waiting.is_finished());
    assert!(poll(&app, "legacy-marker-query", "query").await.is_null());
    assert!(poll(&app, "without-rate", "query").await.is_null());
    assert!(poll(&app, "capable", "query").await.is_null());
    let picked = await_query(&app, "standby").await;
    assert_eq!(picked["query_task_id"], query["query_task_id"]);
    assert_eq!(picked["query_task_attempt"], 2);
    assert_eq!(picked["workflow_task_turns"], query["workflow_task_turns"]);
    assert_eq!(picked["workflow_task_turn_inputs"], query["workflow_task_turn_inputs"]);
    let (status, answered) = request_protocol(&app, "POST", &format!("{query_path}/complete"), json!({
        "lease_owner":"standby","query_task_attempt":picked["query_task_attempt"],
        "result_envelope":envelope(Payload::Long(7)),
    }), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    assert_eq!(waiting.await.unwrap().0, StatusCode::OK);

    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn negotiated_claims_present_only_the_pending_resume_input() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    let worker = "negotiated-resume";
    let mut registration = registration(worker, "test");
    registration["capabilities"] = json!(["cooperative_cancellation"]);
    registration["capability_manifest"] = json!({
        "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
        "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
        "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
        "workflow_task_turns":{"supported":true,"minimum_protocol_version":"1.24"}
    });
    let (status, registered) = request_protocol(&app, "POST", "/api/worker/register", registration, "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    assert_eq!(registered["protocol_version"], "1.24");
    let run = start(&app, "tracked-resume").await;
    let pending = "workflow_task_pending_input";
    let inputs = "workflow_task_turn_inputs";
    let assert_pending = |task: &Value, event_type: &str, turn: i64| {
        assert_eq!(task["run_id"], run["run_id"]);
        let event = task["history_events"].as_array().unwrap().iter().find(|event| event["event_type"] == event_type).unwrap();
        let expected = json!({"history_sequence":event["sequence"],"turn_sequence":turn});
        assert_eq!(task[pending], expected);
        assert_eq!(task["workflow_task_turn"]["turn_sequence"], turn);
        assert!(!task[inputs].as_array().unwrap().contains(&expected));
        expected
    };
    let poll_path = "/api/worker/workflow-tasks/poll";
    let poll_body = |id: &str, timeout| json!({"worker_id":worker,"task_queue":"test",
        "timeout_seconds":timeout,"poll_request_id":id});
    let claim = async |id: &str, timeout| {
        let (status, answer) = request_protocol(&app, "POST", poll_path, poll_body(id, timeout), "1.24").await;
        assert_eq!(status, StatusCode::OK, "poll {id}: {}", answer["reason"]);
        answer["task"].clone()
    };
    let finish = |task: Value, commands| {
        let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
        let body = completion(&task, commands);
        let app = &app;
        async move {
            let (status, answer) = request_protocol(app, "POST", &path, body, "1.24").await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(answer["recorded"], true, "{answer}");
        }
    };

    let initial = claim("initial", 0).await;
    assert!(initial.get(pending).is_none());
    finish(initial, json!([{"type":"start_timer","delay_seconds":0}])).await;
    let timed = claim("timer", 2).await;
    let timer_reference = assert_pending(&timed, "TimerFired", 2);
    assert_eq!(claim("timer", 2).await, timed);
    finish(timed, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;

    let (status, signal) = request(&app, "POST", "/api/workflows/tracked-resume/signal/finish",
        json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{signal}");
    let signalled = claim("signal", 2).await;
    // The task has applied the signal already.
    assert!(signalled.get(pending).is_none(), "{signalled}");
    assert_eq!(signalled[inputs], json!([timer_reference,
        {"history_sequence":applied(&signalled)[0]["sequence"],"turn_sequence":3}]));
    finish(signalled, json!([{
        "type":"schedule_activity","activity_type":"activity","arguments":envelope(Payload::Array(vec![])),
    }])).await;

    let activity = poll(&app, worker, "activity").await;
    let path = format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap());
    let (status, complete) = request_protocol(&app, "POST", &path, json!({
        "lease_owner":worker,"activity_attempt_id":activity["activity_attempt_id"],
        "result":envelope(Payload::Long(7)),"workflow_poll":poll_body("activity", 0),
    }), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{complete}");
    let activity_resume = complete["workflow_poll"]["answer"]["task"].clone();
    let activity_reference = assert_pending(&activity_resume, "ActivityCompleted", 4);
    assert_eq!(claim("activity", 0).await, activity_resume);

    let prefix = format!("/api/worker/workflow-tasks/{}", activity_resume["task_id"].as_str().unwrap());
    let mut checkpoint = completion(&activity_resume, json!([{
        "type":"record_version_marker","change_id":"after-activity","version":1,"min_supported":1,"max_supported":1,
    }]));
    checkpoint["checkpoint_id"] = json!("apply-activity");
    checkpoint["start_sequence"] = json!(4);
    let (status, recorded) = request_protocol(&app, "POST", &format!("{prefix}/cancellation-scopes/checkpoint"), checkpoint, "1.24").await;
    assert_eq!(status, StatusCode::OK, "{recorded}");
    assert_eq!(recorded["checkpointed"], true);
    let (status, failed) = request_protocol(&app, "POST", &format!("{prefix}/fail"), json!({
        "lease_owner":activity_resume["lease_owner"],"workflow_task_attempt":activity_resume["workflow_task_attempt"],
        "failure":{"type":"RuntimeException","message":"retry after checkpoint"},
    }), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    let replacement = claim("activity-replacement", 2).await;
    assert_eq!(replacement["task_id"], failed["next_task_id"]);
    assert_eq!(replacement["workflow_task_turn"], activity_resume["workflow_task_turn"]);
    assert!(replacement.get(pending).is_none());
    assert!(replacement[inputs].as_array().unwrap().contains(&activity_reference));
    finish(replacement, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}])).await;
    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn carried_claims_take_the_next_turn_and_continue_as_new_restarts_numbering() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_recording();
    let app = router(runtime.clone());
    let worker = "tracked-carrier";
    let workflow = "tracked-carried-turns";
    update_worker(&app, worker).await;
    let run = start(&app, workflow).await;
    let original = poll(&app, worker, "workflow").await;
    assert_eq!(original["workflow_task_turn"], json!({"turn_sequence":1,"history_start_sequence":2,"history_end_sequence":null}));

    let (status, admitted) = request(&app, "POST", &format!("/api/workflows/{workflow}/update/set"), json!({
        "input":envelope(Payload::Array(vec![Payload::Long(7)])),"wait_for":"accepted",
    })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{admitted}");
    let carrier = json!({"worker_id":worker,"task_queue":"test","timeout_seconds":0,"poll_request_id":"tracked-update-carrier"});
    let mut emitting_completion = completion(&original, json!([{"type":"open_signal_wait","signal_name":"finish"}]));
    emitting_completion["workflow_poll"] = carrier.clone();
    let path = format!("/api/worker/workflow-tasks/{}/complete", original["task_id"].as_str().unwrap());
    let (status, original_receipt) = request(&app, "POST", &path, emitting_completion.clone()).await;
    assert_eq!(status, StatusCode::OK, "{original_receipt}");
    let carried = &assert_granted(&original_receipt["workflow_poll"])["task"];
    assert_eq!(carried["run_id"], run["run_id"]);
    assert_eq!(applied_update(&carried), admitted["update_id"]);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    // The turn begins with the history that its task was handed out with.
    let cut = &history.as_array().unwrap().last().unwrap()["sequence"];
    assert_eq!(carried["workflow_task_turn"], json!({"turn_sequence":2,"history_start_sequence":cut,"history_end_sequence":null}));
    let retained = json!({"run_id":run["run_id"],"workflow_task_turn":carried["workflow_task_turn"]});
    assert_eq!(original_receipt["carried_workflow_task_turn"], retained);
    let predecessor = text_rows(&database,
        "SELECT CAST(turn_sequence AS TEXT),CAST(history_end_sequence AS TEXT) FROM dw_workflow_turns WHERE turn_sequence=1",
        "SELECT turn_sequence::text,history_end_sequence::text FROM dw_workflow_turns WHERE turn_sequence=1",
        "SELECT CAST(turn_sequence AS CHAR),CAST(history_end_sequence AS CHAR) FROM dw_workflow_turns WHERE turn_sequence=1").await;
    // The first turn ends before what the next one was handed out with.
    let applied_at = history.as_array().unwrap().iter().find(|event| event["event_type"] == "UpdateApplied").unwrap()["sequence"].as_i64().unwrap();
    assert_eq!(predecessor, [("1".into(), (applied_at - 1).to_string())]);
    let (status, replay) = request(&app, "POST", "/api/worker/workflow-tasks/poll", carrier).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(&replay["task"], carried);
    let (status, done) = finish_task(&app, carried, json!([{"type":"complete_update","update_id":admitted["update_id"],
        "result":envelope(Payload::Long(7))}])).await;
    assert_eq!(status, StatusCode::OK, "{done}");

    let (status, signalled) = request(&app, "POST", &format!("/api/workflows/{workflow}/signal/finish"),
        json!({"input":envelope(Payload::Array(vec![Payload::Long(7)]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{signalled}");
    let before_continuation = poll(&app, worker, "workflow").await;
    assert_eq!(before_continuation["workflow_task_turn"]["turn_sequence"], 3);
    let mut body = completion(&before_continuation, json!([{"type":"continue_as_new"}]));
    body["workflow_poll"] = json!({"worker_id":worker,"task_queue":"test","timeout_seconds":0,"poll_request_id":"tracked-new-run-carrier"});
    let path = format!("/api/worker/workflow-tasks/{}/complete", before_continuation["task_id"].as_str().unwrap());
    let (status, answer) = request(&app, "POST", &path, body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let successor = &assert_granted(&answer["workflow_poll"])["task"];
    assert_ne!(successor["run_id"], run["run_id"]);
    assert_eq!(successor["workflow_id"], run["workflow_id"]);
    let history = run_history(&app, &successor["workflow_id"], &successor["run_id"]).await;
    let cut = &history.as_array().unwrap().last().unwrap()["sequence"];
    assert_eq!(successor["workflow_task_turn"], json!({"turn_sequence":1,"history_start_sequence":cut,"history_end_sequence":null}));
    drop(app);
    runtime.close().await;

    let runtime = database.open().await.unwrap().with_workflow_turn_recording();
    let app = router(runtime.clone());
    let path = format!("/api/worker/workflow-tasks/{}/complete", original["task_id"].as_str().unwrap());
    let (status, retry) = request(&app, "POST", &path, emitting_completion).await;
    assert_eq!(status, StatusCode::OK, "{retry}");
    assert_eq!(retry["recorded"], false);
    assert_eq!(retry["run_status"], original_receipt["run_status"]);
    assert_eq!(retry["carried_workflow_task_turn"], retained);
    assert!(retry.get("workflow_poll").is_none(), "{retry}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn workflow_carrier_and_ordinary_polls_share_laravel_id_normalization_in_both_orders() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let vectors: Value = serde_json::from_str(include_str!("../../resources/platform-protocol-specs/carried-poll-v1-vectors.json")).unwrap();
    assert_eq!(vectors["workflow_request_id_padding"].as_array().unwrap().len(), 3);
    for (index, padding) in vectors["workflow_request_id_padding"].as_array().unwrap().iter().enumerate() {
        let padding = padding.as_str().unwrap();
        for ordinary_first in [false, true] {
            let name = format!("normalized-carrier-{index}-{ordinary_first}");
            let queue = name.clone();
            let owner = name.clone();
            assert_eq!(request(&app, "POST", "/api/worker/register", registration(&owner, &queue)).await.0, StatusCode::CREATED);
            assert_eq!(request(&app, "POST", "/api/workflows", json!({"workflow_id":format!("{name}-parent"),
                "workflow_type":"echo","task_queue":queue,"input":envelope(Payload::Array(vec![]))})).await.0, StatusCode::CREATED);
            let ordinary = json!({"worker_id":owner,"task_queue":queue,"timeout_seconds":0});
            let parent = request(&app, "POST", "/api/worker/workflow-tasks/poll", ordinary.clone()).await.1["task"].clone();
            let next = request(&app, "POST", "/api/workflows", json!({"workflow_id":name,
                "workflow_type":"echo","task_queue":queue,"input":envelope(Payload::Array(vec![]))})).await;
            assert_eq!(next.0, StatusCode::CREATED, "{}", next.1);
            let mut padded = ordinary.clone();
            padded["poll_request_id"] = json!(format!(" \t{padding}logical-id{padding} \t"));
            let mut plain = ordinary;
            plain["poll_request_id"] = json!("logical-id");
            let prior = if ordinary_first {
                let first = request(&app, "POST", "/api/worker/workflow-tasks/poll", padded.clone()).await;
                assert_eq!(first.0, StatusCode::OK, "{}", first.1);
                Some(first.1)
            } else { None };
            let carried = if ordinary_first { plain.clone() } else { padded.clone() };
            let mut body = completion(&parent, json!([{"type":"record_side_effect","result":envelope(Payload::Null)}]));
            body["workflow_poll"] = carried;
            let complete = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", parent["task_id"].as_str().unwrap()), body).await;
            assert_eq!(complete.0, StatusCode::OK, "{}", complete.1);
            let answer = assert_granted(&complete.1["workflow_poll"]);
            assert_eq!(answer["task"]["run_id"], next.1["run_id"]);
            assert_eq!(answer["task"]["workflow_task_attempt"], 1);
            if let Some(first) = prior { assert_poll_replay(&first, answer, "ordinary to carrier shares one original lease"); }
            for id in [plain, padded] {
                let replay = request(&app, "POST", "/api/worker/workflow-tasks/poll", id).await;
                assert_eq!(replay.0, StatusCode::OK, "{}", replay.1);
                assert_poll_replay(answer, &replay.1, "both workflow spellings recover the same original lease");
            }
        }
    }
    runtime.close().await;
    drop(app);
    database.remove().await;
}

#[tokio::test]
async fn embedded_workflow_history_uses_normal_compression_and_survives_cold_replay() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "compressed-carrier", json!(["echo"]), json!(["activity"])).await;
    start(&app, "compressed-carrier").await;
    let task = poll(&app, "compressed-carrier", "workflow").await;
    assert_eq!(finish_task(&app, &task, json!([{"type":"schedule_activity","activity_type":"activity","arguments":envelope(Payload::Array(vec![]))}])).await.0, StatusCode::OK);
    for index in 0..55 {
        let signal = request(&app, "POST", "/api/workflows/compressed-carrier/signal/note", json!({"input": [index]})).await;
        assert_eq!(signal.0, StatusCode::ACCEPTED, "{}", signal.1);
    }
    assert_eq!(request(&app, "POST", "/api/worker/heartbeat", json!({"worker_id":"compressed-carrier"})).await.0, StatusCode::OK);
    let activity = poll(&app, "compressed-carrier", "activity").await;
    let carried = json!({"worker_id":"compressed-carrier","task_queue":"test","timeout_seconds":0,
        "poll_request_id":"compressed-original","history_page_size":100,"accept_history_encoding":"gzip,deflate"});
    let before = chrono::Utc::now().timestamp_millis();
    let done = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
        json!({"lease_owner":"compressed-carrier","activity_attempt_id":activity["activity_attempt_id"],"result":envelope(Payload::Null),"workflow_poll":carried})).await;
    assert_eq!(done.0, StatusCode::OK, "{}", done.1);
    let answer = assert_granted(&done.1["workflow_poll"]).clone();
    let clock = chrono::DateTime::parse_from_rfc3339(answer["server_time"].as_str().unwrap()).unwrap();
    assert!((before..=chrono::Utc::now().timestamp_millis()).contains(&clock.timestamp_millis()));
    assert!(answer["task"]["history_events"].as_array().unwrap().is_empty());
    assert!(answer["task"]["history_events_compressed"].is_string());
    assert_eq!(answer["task"]["history_events_encoding"], "gzip");
    let normal = request(&app, "POST", "/api/worker/workflow-tasks/poll", carried.clone()).await;
    assert_eq!(normal.0, StatusCode::OK, "{}", normal.1);
    assert_poll_replay(&answer, &normal.1, "compressed answer is the normal page and lease");
    runtime.close().await;
    drop(app);
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let cold = request(&app, "POST", "/api/worker/workflow-tasks/poll", carried).await;
    assert_eq!(cold.0, StatusCode::OK, "{}", cold.1);
    assert_poll_replay(&answer, &cold.1, "cold normal recovery retains the original compressed page, attempt and deadline");
    runtime.close().await;
    drop(app);
    database.remove().await;
}

// Server #2096: a worker that negotiated turns may send 1.24 on a heartbeat.
#[cfg(debug_assertions)]
#[tokio::test]
async fn a_heartbeat_takes_the_protocol_of_a_negotiated_turn_claim() {
    let database = TestDatabase::new().await;
    let stored = database.open().await.unwrap();
    let ordinary = router(stored.clone());
    let runtime = stored.with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    start(&app, "turn-heartbeat").await;
    let (status, registered) = request_protocol(&app, "POST", "/api/worker/register", json!({
        "worker_id":"turn-aware","runtime":"go","task_queue":"test","supported_workflow_types":["echo"],"supported_activity_types":[],
        "capability_manifest":{
            "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
            "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
            "workflow_task_turns":{"supported":true,"minimum_protocol_version":"1.24"}
        }
    }), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    let (status, answer) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"turn-aware","task_queue":"test","timeout_seconds":0}), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let task = &answer["task"];
    assert!(task["workflow_task_turn"].is_object(), "{answer}");

    let path = format!("/api/worker/workflow-tasks/{}/heartbeat", task["task_id"].as_str().unwrap());
    let fence = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    let lease = |answer: &Value| chrono::DateTime::parse_from_rfc3339(answer["lease_expires_at"].as_str().unwrap()).unwrap();
    let (status, mut base) = request_protocol(&app, "POST", &path, fence.clone(), "1.20").await;
    assert_eq!((status, &base["renewed"]), (StatusCode::OK, &json!(true)), "{base}");
    let (status, mut turns) = request_protocol(&app, "POST", &path, fence.clone(), "1.24").await;
    assert_eq!((status, &turns["renewed"]), (StatusCode::OK, &json!(true)), "{turns}");
    assert!(lease(&turns) >= lease(&base), "{base} {turns}");
    for answer in [&mut base, &mut turns] {
        answer.as_object_mut().unwrap().remove("lease_expires_at");
    }
    assert_eq!(turns, base);

    // A stale attempt is refused in the same way for both versions.
    let mut stale = fence.clone();
    stale["workflow_task_attempt"] = json!(task["workflow_task_attempt"].as_i64().unwrap() + 1);
    let base = request_protocol(&app, "POST", &path, stale.clone(), "1.20").await;
    assert_eq!(base.0, StatusCode::CONFLICT, "{}", base.1);
    assert_eq!(request_protocol(&app, "POST", &path, stale, "1.24").await, base);

    // No other version above 1.20 is accepted, and 1.24 only with turns.
    for (app, version) in [(&app, "1.21"), (&app, "1.23"), (&app, "1.25"), (&ordinary, "1.24")] {
        let (status, refused) = request_protocol(app, "POST", &path, fence.clone(), version).await;
        assert_eq!((status, &refused["reason"]), (StatusCode::BAD_REQUEST, &json!("unsupported_protocol_version")), "{version}: {refused}");
    }
    runtime.close().await;
    database.remove().await;
}

// The published list of routes that take 1.24 is the one the Server uses.
#[cfg(debug_assertions)]
#[tokio::test]
async fn the_published_task_routes_take_the_turn_protocol() {
    let spec = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml")).unwrap();
    let published: Vec<&str> = spec.split_once("  versioned_posts:\n").unwrap().1
        .lines().map_while(|line| line.strip_prefix("    - ")).collect();
    let routes: Vec<&str> = spec.lines()
        .filter_map(|line| line.strip_prefix("  /worker/")?.strip_suffix(':'))
        .filter(|route| route.starts_with("workflow-tasks/") || route.starts_with("activity-tasks/"))
        .collect();
    assert!(routes.len() > 25, "{routes:?}");
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    let mut accepted = Vec::new();
    for route in &routes {
        let path = format!("/api/worker/{route}").replace("{taskId}", "probe-x").replace("{attemptId}", "probe-y");
        assert!(!path.contains('{'), "{path}");
        let (_, body) = request_protocol_with(&app, "POST", &path, json!({}), "1.24", Some("protocol version probe")).await;
        if body["reason"] != "unsupported_protocol_version" {
            accepted.push(format!("/worker/{route}"));
        }
    }
    accepted.sort_unstable();
    let mut published: Vec<String> = published.into_iter().map(str::to_owned).collect();
    published.sort_unstable();
    assert_eq!(accepted, published);
    runtime.close().await;
    database.remove().await;
}
