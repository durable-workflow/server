//! Server #2039: external payload file I/O runs outside the cluster-wide write
//! lock while fencing content-addressed deletes against concurrent uploads
//! across namespaces and recovering cleanly after crashes on SQLite, PostgreSQL
//! and MySQL/MariaDB.
use super::*;
use sqlx::AssertSqlSafe;

async fn upload_bytes(router: &Router, namespace: &str, bytes: &[u8]) -> (StatusCode, Value) {
    let (status, _, body) = request(
        router,
        "POST",
        "/api/external-payloads/v1",
        "worker-token",
        namespace,
        Some(&metadata(bytes)),
        Body::from(bytes.to_vec()),
    )
    .await;
    let body = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    (status, body)
}

fn object_file(root: &std::path::Path, reference: &Value) -> std::path::PathBuf {
    let sha = reference["sha256"].as_str().unwrap();
    root.join("avro").join(&sha[..2]).join(sha)
}

async fn cleanup_pass(router: &Router) -> (StatusCode, Value) {
    json_request(
        router,
        "POST",
        "/api/system/external-payload-cleanup/pass",
        "admin-token",
        json!({}),
    )
    .await
}

async fn cleanup_status(router: &Router) -> (StatusCode, Value) {
    json_request(
        router,
        "GET",
        "/api/system/external-payload-cleanup",
        "admin-token",
        Value::Null,
    )
    .await
}

#[tokio::test]
async fn in_flight_deletions_fence_uploads_across_namespaces_and_recover_after_crash() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("objects");
    let (database, runtime, router) = setup(ExternalPayloadConfig::default(), &root).await;
    let (code, body) = json_request(
        &router,
        "POST",
        "/api/namespaces",
        "admin-token",
        json!({"name": "other"}),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    assert_eq!(policy(&router, "other", &root, true).await, StatusCode::OK);

    // 1. Expired upload currently in `deleting` state (Phase 1 committed, Phase 2 pending).
    let bytes = b"shared content addressed payload for expired delete fence";
    let (code, body) = upload_bytes(&router, "default", bytes).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    let reference = body["reference"].clone();
    let ref_id = reference["reference_id"].as_str().unwrap();
    assert!(object_file(&root, &reference).exists());

    // Simulate an active deletion claim with a fresh updated_at.
    let fresh_now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    database
        .execute(AssertSqlSafe(format!(
            "UPDATE runtime_external_payloads SET upload_status='deleting',expires_at='2000-01-01 00:00:00',updated_at='{fresh_now}' WHERE id='{ref_id}'"
        )))
        .await;

    // Both same-namespace and cross-namespace uploads of the identical bytes are fenced.
    for namespace in ["default", "other"] {
        let (code, refused) = upload_bytes(&router, namespace, bytes).await;
        assert_eq!(
            (code, &refused["reason"]),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                &json!("external_payload_unavailable")
            ),
            "namespace {namespace}: {refused}"
        );
    }

    // Unrelated uploads and workflow starts continue normally.
    let (code, other_body) = upload_bytes(&router, "default", b"unrelated payload bytes").await;
    assert_eq!(code, StatusCode::CREATED, "{other_body}");
    let (code, started) = json_request(
        &router,
        "POST",
        "/api/workflows",
        "operator-token",
        json!({
            "workflow_id": "unrelated-write-during-delete",
            "workflow_type": "echo",
            "task_queue": "test",
            "input": []
        }),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{started}");

    // A concurrent cleanup pass skips the fresh `deleting` claim rather than double-deleting.
    let (code, pass) = cleanup_pass(&router).await;
    assert_eq!(code, StatusCode::OK, "{pass}");
    assert_eq!(pass["cleanup"]["skipped"], 1, "{pass}");
    assert!(object_file(&root, &reference).exists());

    // Simulate a crash by aging updated_at past the deleting lease; cleanup recovers it.
    database
        .execute(AssertSqlSafe(format!(
            "UPDATE runtime_external_payloads SET updated_at='2000-01-01 00:00:00' WHERE id='{ref_id}'"
        )))
        .await;
    let (code, pass) = cleanup_pass(&router).await;
    assert_eq!(code, StatusCode::OK, "{pass}");
    assert_eq!(pass["cleanup"]["deleted_backing_objects"], 1, "{pass}");
    assert!(!object_file(&root, &reference).exists());
    assert_eq!(
        count(
            &database,
            AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM runtime_external_payloads WHERE id='{ref_id}'"
            ))
        )
        .await,
        0
    );

    // Once recovered, uploading the same bytes succeeds again.
    let (code, body) = upload_bytes(&router, "other", bytes).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    assert!(object_file(&root, &body["reference"]).exists());

    // 2. Committed retention deletion in `deleting` state fences uploads and recovers after crash.
    let bytes2 = b"shared content addressed payload for retention delete fence";
    let (code, body2) = upload_bytes(&router, "default", bytes2).await;
    assert_eq!(code, StatusCode::CREATED, "{body2}");
    let ref2 = body2["reference"].clone();
    let ref2_id = ref2["reference_id"].as_str().unwrap();
    assert!(object_file(&root, &ref2).exists());

    let deletion_policy = json!({
        "driver": "local",
        "enabled": true,
        "config": { "uri": format!("file://{}", root.display()) }
    })
    .to_string()
    .replace('\'', "''");
    database
        .execute(AssertSqlSafe(format!(
            "INSERT INTO dw_external_payload_deletions(id,namespace,storage_uri,storage_uri_sha256,storage_policy,attempts,failure_code,created_at,updated_at) \
             SELECT 'del-fence-2039','default',storage_uri,storage_uri_sha256,'{deletion_policy}',1,'deleting','{fresh_now}','{fresh_now}' \
             FROM runtime_external_payloads WHERE id='{ref2_id}'"
        )))
        .await;
    database
        .execute(AssertSqlSafe(format!(
            "DELETE FROM runtime_external_payloads WHERE id='{ref2_id}'"
        )))
        .await;

    // An in-flight `deleting` row counts as pending, not failed or blocked.
    let (code, status) = cleanup_status(&router).await;
    assert_eq!(code, StatusCode::OK, "{status}");
    assert_eq!(
        status["retention_cleanup"],
        json!({"pending": 1, "failed": 0, "blocked": 0}),
        "{status}"
    );

    // Same-namespace and cross-namespace uploads of the same bytes are fenced.
    for namespace in ["default", "other"] {
        let (code, refused) = upload_bytes(&router, namespace, bytes2).await;
        assert_eq!(
            (code, &refused["reason"]),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                &json!("external_payload_unavailable")
            ),
            "retention fence namespace {namespace}: {refused}"
        );
    }

    // A fresh in-flight retention deletion is not double-claimed by another cleanup pass.
    let (code, pass) = cleanup_pass(&router).await;
    assert_eq!(code, StatusCode::MULTI_STATUS, "{pass}");
    assert_eq!(
        pass["cleanup"]["retention_cleanup"],
        json!({"pending": 1, "failed": 0, "blocked": 0}),
        "{pass}"
    );
    assert!(object_file(&root, &ref2).exists());

    // After the crashed worker's lease expires, cleanup deletes both the file and the row.
    database
        .execute("UPDATE dw_external_payload_deletions SET updated_at='2000-01-01 00:00:00' WHERE id='del-fence-2039'")
        .await;
    let (code, pass) = cleanup_pass(&router).await;
    assert_eq!(code, StatusCode::OK, "{pass}");
    assert_eq!(
        pass["cleanup"]["retention_cleanup"],
        json!({"pending": 0, "failed": 0, "blocked": 0}),
        "{pass}"
    );
    assert!(!object_file(&root, &ref2).exists());

    let (code, body2_again) = upload_bytes(&router, "default", bytes2).await;
    assert_eq!(code, StatusCode::CREATED, "{body2_again}");
    assert!(object_file(&root, &body2_again["reference"]).exists());
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn abandoned_writing_upload_is_discovered_and_removed_by_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("objects");
    let (database, runtime, router) = setup(ExternalPayloadConfig::default(), &root).await;

    let bytes = b"abandoned writing upload discovered by cleanup";
    let (code, body) = upload_bytes(&router, "default", bytes).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    let reference = body["reference"].clone();
    let ref_id = reference["reference_id"].as_str().unwrap();
    assert!(object_file(&root, &reference).exists());

    // Simulate a crash after local.put() wrote the file but before promotion to `ready`.
    database
        .execute(AssertSqlSafe(format!(
            "UPDATE runtime_external_payloads SET upload_status='writing',expires_at='2000-01-01 00:00:00' WHERE id='{ref_id}'"
        )))
        .await;
    let (code, status) = cleanup_status(&router).await;
    assert_eq!(code, StatusCode::OK, "{status}");
    assert_eq!(status["cleanup"]["backlog"]["failed_registration_objects"], 1, "{status}");

    let (code, pass) = cleanup_pass(&router).await;
    assert_eq!(code, StatusCode::OK, "{pass}");
    assert_eq!(pass["cleanup"]["deleted_backing_objects"], 1, "{pass}");
    assert!(!object_file(&root, &reference).exists());
    assert_eq!(
        count(&database, "SELECT COUNT(*) FROM runtime_external_payloads").await,
        0
    );
    runtime.close().await;
    database.remove().await;
}
