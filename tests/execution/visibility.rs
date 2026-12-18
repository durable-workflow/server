use super::*;

async fn visible(app: &Router, query: &str) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/workflows?{query}"))
                .header("authorization", "Bearer test-token")
                .header("x-namespace", "default")
                .header("x-durable-workflow-control-plane-version", "2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "visibility listing endpoint"
    );
    serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
}

#[tokio::test]
async fn visibility_pages_filter_original_runs_and_preserve_cancelled_peer() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(
        &app,
        "visibility-worker",
        json!(["echo", "peer"]),
        json!([]),
    )
    .await;
    let root = start(&app, "visibility-root").await;
    let task = poll(&app, "visibility-worker", "workflow").await;
    assert_eq!(
        finish_task(
            &app,
            &task,
            json!([{"type":"complete_workflow",
        "result":envelope(Payload::Long(9007199254740993))}])
        )
        .await
        .0,
        StatusCode::OK
    );
    let peer = request(
        &app,
        "POST",
        "/api/workflows",
        json!({"workflow_id":"visibility-root-pending",
        "workflow_type":"peer", "task_queue":"test", "input":envelope(Payload::Array(vec![]))}),
    )
    .await;
    assert_eq!(peer.0, StatusCode::CREATED);
    start(&app, "foreign-workflow").await;
    let first = visible(&app, "query=visibility-root&page_size=1").await;
    assert_eq!(first["workflow_count"], 1);
    assert_eq!(first["workflows"][0]["run_id"], peer.1["run_id"]);
    assert_eq!(first["workflows"][0]["status_bucket"], "running");
    assert_eq!(first["next_page_token"], "MQ==");
    let second = visible(
        &app,
        "query=visibility-root&page_size=1&next_page_token=MQ%3D%3D",
    )
    .await;
    assert_eq!(second["workflows"][0]["run_id"], root["run_id"]);
    assert_eq!(second["workflows"][0]["status_bucket"], "completed");
    assert_eq!(second["next_page_token"], Value::Null);
    assert_eq!(
        visible(
            &app,
            "query=visibility-root&status=running&workflow_type=peer"
        )
        .await["workflow_count"],
        1
    );
    assert_eq!(
        visible(
            &app,
            "query=visibility-root&status=running&workflow_type=echo"
        )
        .await["workflow_count"],
        0
    );
    assert_eq!(
        visible(
            &app,
            "query=visibility-root&status=completed&workflow_type=peer"
        )
        .await["workflow_count"],
        0
    );
    assert_eq!(
        visible(&app, "query=visibility-root&status=failed").await["workflow_count"],
        0
    );
    let cancelled = request(
        &app,
        "POST",
        &format!(
            "/api/workflows/visibility-root-pending/runs/{}/cancel",
            peer.1["run_id"].as_str().unwrap()
        ),
        json!({"reason":"visibility cleanup λ"}),
    )
    .await;
    assert_eq!(cancelled.0, StatusCode::OK);
    let failed = visible(&app, "query=visibility-root&status=failed").await;
    assert_eq!(failed["workflow_count"], 1);
    assert_eq!(failed["workflows"][0]["run_id"], peer.1["run_id"]);
    assert_eq!(failed["workflows"][0]["status"], "cancelled");
    assert_eq!(failed["workflows"][0]["is_terminal"], true);
    assert!(failed["workflows"][0]["closed_at"].is_string());
    let described = request(&app, "GET", "/api/workflows/visibility-root", Value::Null).await;
    assert_eq!(described.1["status_bucket"], "completed");
    assert_eq!(described.1["is_current_run"], true);
    assert_eq!(described.1["run_count"], 1);
    assert_eq!(described.1["control_plane"]["operation"], "describe");
    let selected = request(
        &app,
        "GET",
        &format!(
            "/api/workflows/visibility-root/runs/{}",
            root["run_id"].as_str().unwrap()
        ),
        Value::Null,
    )
    .await;
    assert_eq!(selected.0, StatusCode::OK);
    assert_eq!(
        selected.1["control_plane"]["schema"],
        "durable-workflow.v2.control-plane-response"
    );
    assert_eq!(selected.1["control_plane"]["operation"], "describe_run");
    assert_eq!(selected.1["control_plane"]["run_id"], root["run_id"]);
    assert_eq!(
        selected.1["control_plane"]["contract"]["required_fields"],
        json!(["workflow_id"])
    );
    assert_eq!(
        selected.1["control_plane"]["contract"]["success_fields"],
        json!(["run_id"])
    );
    let history = request(
        &app,
        "GET",
        &format!(
            "/api/workflows/visibility-root/runs/{}/history?page_size=1",
            root["run_id"].as_str().unwrap()
        ),
        Value::Null,
    )
    .await;
    assert_eq!(history.0, StatusCode::OK);
    assert_eq!(history.1["control_plane"]["operation"], "history");
    assert_eq!(history.1["control_plane"]["workflow_id"], "visibility-root");
    assert_eq!(history.1["control_plane"]["run_id"], root["run_id"]);
    assert_eq!(
        history.1["control_plane"]["next_page_token"],
        history.1["next_page_token"]
    );
    assert_eq!(
        history.1["control_plane"]["contract"]["required_fields"],
        json!(["workflow_id", "run_id"])
    );
    assert_eq!(
        history.1["control_plane"]["contract"]["success_fields"],
        json!(["next_page_token"])
    );
    assert_eq!(history.1["events"].as_array().unwrap().len(), 1);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn visibility_advertises_canonical_cli_contract_and_bounds_pages() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let cluster = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(
        cluster.1["control_plane"]["request_contract"]["operations"]["list"]["fields"]["status"]["canonical_values"],
        json!(["running", "completed", "failed"])
    );
    // Published PHP advertises cancelled and terminated as rejected aliases
    // but its list rule accepts them as exact statuses, as native does.
    for status in ["cancelled", "terminated"] {
        let accepted = request(&app, "GET", &format!("/api/workflows?status={status}"), Value::Null).await;
        assert_eq!(accepted.0, StatusCode::OK, "{}", accepted.1);
    }
    for status in ["pending", "waiting", "unknown"] {
        let rejected = request(
            &app,
            "GET",
            &format!("/api/workflows?status={status}"),
            Value::Null,
        )
        .await;
        assert_eq!(rejected.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(rejected.1["reason"], "validation_failed");
        assert!(rejected.1["validation_errors"]["status"].is_array());
    }
    for size in ["0", "201", "nonnumeric"] {
        let rejected = request(
            &app,
            "GET",
            &format!("/api/workflows?page_size={size}"),
            Value::Null,
        )
        .await;
        assert_eq!(rejected.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(rejected.1["validation_errors"]["page_size"].is_array());
    }
    assert_eq!(visible(&app, "page_size=200").await["workflow_count"], 0);
    // Frozen PHP treats an invalid offset cursor as the first page.
    assert_eq!(
        visible(&app, "page_size=1&next_page_token=invalid").await["next_page_token"],
        Value::Null
    );
    runtime.close().await;
    database.remove().await;
}

async fn register_build(app: &Router, worker: &str, build: Option<&str>, types: Value) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({"worker_id":worker,"task_queue":"test",
        "runtime":"php","build_id":build,"supported_workflow_types":types,"supported_activity_types":[]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn start_type(app: &Router, workflow: &str, workflow_type: &str) -> Value {
    let (status, body) = request(app, "POST", "/api/workflows", json!({"workflow_id":workflow,"workflow_type":workflow_type,
        "task_queue":"test","input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

/// The compatibility fields of a listed row.
fn listed_compatibility(row: &Value) -> Value {
    json!([row["compatibility"], row["compatibility_status"], row["compatibility_supported_in_fleet"], row["compatibility_fleet_reason"]])
}

// Server #1791: a page with build-pinned runs lists them with the pin and
// the fleet support describe reports, as published PHP's list did, instead
// of refusing the whole page.
#[tokio::test]
async fn visibility_lists_build_pinned_runs_with_their_fleet_support() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    // Started before any worker registers: unpinned.
    for workflow in ["plain-1", "plain-2"] {
        start_type(&app, workflow, "echo").await;
    }
    // Pinned to the one build serving its type, whose worker then leaves.
    register_build(&app, "v6-worker", Some("checkout-v6"), json!(["legacy"])).await;
    start_type(&app, "legacy-1", "legacy").await;
    // Pinned to checkout-v7 and completed by its worker.
    register_build(&app, "v7-worker", Some("checkout-v7"), json!(["echo"])).await;
    let pinned = start_type(&app, "pinned-1", "echo").await;
    let mut task = poll(&app, "v7-worker", "workflow").await;
    while task["workflow_id"] != "pinned-1" {
        assert_ne!(task, Value::Null);
        task = poll(&app, "v7-worker", "workflow").await;
    }
    assert_eq!(task["compatibility"], "checkout-v7", "{task}");
    let (status, body) = finish_task(&app, &task,
        json!([{"type":"complete_workflow","result":envelope(Payload::Array(vec![]))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    database.execute("UPDATE workflow_worker_registrations SET last_heartbeat_at='2001-01-01 00:00:00' WHERE worker_id='v6-worker'").await;

    let listed = visible(&app, "page_size=10&count=bounded").await;
    assert_eq!(listed["workflow_count"], 4, "{listed}");
    assert_eq!(listed["count"]["value"], 4, "{listed}");
    let rows = listed["workflows"].as_array().unwrap();
    let ids: Vec<&str> = rows.iter().map(|row| row["workflow_id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["pinned-1", "legacy-1", "plain-2", "plain-1"]);
    for row in rows {
        // Every row carries the pin and status describe reports for its run.
        let (status, described) = request(&app, "GET",
            &format!("/api/workflows/{}/runs/{}", row["workflow_id"].as_str().unwrap(), row["run_id"].as_str().unwrap()),
            Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{described}");
        for field in ["compatibility", "compatibility_status", "compatibility_supported_in_fleet"] {
            assert_eq!(row[field], described[field], "{field} of {row}");
        }
    }
    let row = |workflow: &str| rows.iter().find(|row| row["workflow_id"] == workflow).unwrap().clone();
    assert_eq!(row("pinned-1")["run_id"], pinned["run_id"]);
    assert_eq!(row("pinned-1")["status"], "completed");
    assert_eq!(listed_compatibility(&row("pinned-1")), json!(["checkout-v7", "compatible", true, null]));
    // PHP's list reason names the queue and the pin, without describe's
    // list of the builds active workers advertise.
    assert_eq!(listed_compatibility(&row("legacy-1")), json!(["checkout-v6", "no_compatible_worker", false,
        "No active worker heartbeat for task queue [test] advertises compatibility [checkout-v6]."]));
    for workflow in ["plain-1", "plain-2"] {
        assert_eq!(listed_compatibility(&row(workflow)), json!([null, "compatible", true, null]), "{workflow}");
    }

    // Filters still select, and pinned rows keep their fields under them.
    let legacy = visible(&app, "workflow_type=legacy").await;
    assert_eq!(legacy["workflow_count"], 1, "{legacy}");
    assert_eq!(listed_compatibility(&legacy["workflows"][0]), listed_compatibility(&row("legacy-1")));
    let completed = visible(&app, "status=completed").await;
    assert_eq!(completed["workflow_count"], 1, "{completed}");
    assert_eq!(completed["workflows"][0]["workflow_id"], "pinned-1");
    let running = visible(&app, "status=running").await;
    let running: Vec<&str> = running["workflows"].as_array().unwrap().iter()
        .map(|row| row["workflow_id"].as_str().unwrap()).collect();
    assert_eq!(running, ["legacy-1", "plain-2", "plain-1"]);
    let built = visible(&app, "query=BuildId%20%3D%20%22checkout-v7%22").await;
    assert_eq!(built["workflow_count"], 1, "{built}");
    assert_eq!(listed_compatibility(&built["workflows"][0]), json!(["checkout-v7", "compatible", true, null]));
    let text = visible(&app, "query=legacy").await;
    assert_eq!(text["workflow_count"], 1, "{text}");

    // Paging walks the mixed list one row at a time.
    let mut walked = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let query = match &token {
            Some(token) => format!("page_size=1&next_page_token={token}"),
            None => "page_size=1".to_owned(),
        };
        let page = visible(&app, &query).await;
        assert_eq!(page["workflow_count"], 1, "{page}");
        let listed = &page["workflows"][0];
        assert_eq!(listed_compatibility(listed), listed_compatibility(&row(listed["workflow_id"].as_str().unwrap())));
        walked.push(listed["workflow_id"].as_str().unwrap().to_owned());
        match page["next_page_token"].as_str() {
            Some(next) => token = Some(next.to_owned()),
            None => break,
        }
    }
    assert_eq!(walked, ids);

    // The pinned build's worker returns: its run is supported again.
    register_build(&app, "v6-worker", Some("checkout-v6"), json!(["legacy"])).await;
    let legacy = visible(&app, "workflow_type=legacy").await;
    assert_eq!(listed_compatibility(&legacy["workflows"][0]), json!(["checkout-v6", "compatible", true, null]));
    runtime.close().await;
    database.remove().await;
}
