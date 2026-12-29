//! The external payload storage diagnostic, as PHP's StorageController::test
//! runs it: a generated small and large payload written to, read from and
//! deleted from the namespace's configured driver. Native serves the local
//! driver; other drivers are refused as unavailable in this runtime.
use super::{
    Result, Runtime, RuntimeError,
    validation::{Rule, Rules, request_fields, validate},
    store::id,
};
use crate::external_payload::{REFERENCE_SCHEMA, Reference};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const RULES: &Rules = &[
    ("driver", &[Rule::Nullable, Rule::String, Rule::In(&["local", "s3", "gcs", "azure", "custom"])]),
    ("small_payload_bytes", &[Rule::Required, Rule::Integer, Rule::Min(1), Rule::Max(1_048_576)]),
    ("large_payload_bytes", &[Rule::Required, Rule::Integer, Rule::Min(1), Rule::Max(16_777_216)]),
];

fn diagnostic(
    reason: &str,
    message: &str,
    namespace: &str,
    driver: Option<&str>,
    extra: Value,
) -> RuntimeError {
    let mut response = json!({"status":"failed","reason":reason,"message":message,
        "namespace":namespace,"driver":driver});
    if let (Some(response), Value::Object(extra)) = (response.as_object_mut(), extra) {
        response.extend(extra);
    }
    RuntimeError::Protocol {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        response,
    }
}

fn hex(digest: impl AsRef<[u8]>) -> String {
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn round_trip(
    runtime: &Runtime,
    local: &crate::external_payload::LocalStorage,
    fill: u8,
    bytes: i64,
    payload_name: &str,
) -> Result<Value> {
    let payload = vec![fill; usize::try_from(bytes).unwrap_or_default()];
    let sha256 = hex(Sha256::digest(&payload));
    let reference = Reference {
        schema: REFERENCE_SCHEMA,
        reference_id: format!("ep_{}", id()),
        codec: "avro",
        size_bytes: bytes,
        sha256: sha256.clone(),
    };
    let uri = local
        .uri_for(&reference)
        .map_err(super::external_transport::snapshot_error)?;
    let outcome = runtime
        .storage_test_round_trip(
            local,
            reference,
            payload,
            runtime.external.max_bytes,
            runtime.external.workers.clone(),
        )
        .await?;
    if let Err(failure) = outcome {
        // Only the step, the classified reason and the cleanup outcome are
        // reported: never a path, URI or the storage's own error text.
        let (status, reason) = super::external_transport::snapshot_outcome(&failure.error);
        let retryable = status == StatusCode::SERVICE_UNAVAILABLE;
        return Err(RuntimeError::Protocol {
            status,
            response: json!({"status":"failed","reason":reason,
                "message":super::external_transport::message(reason),"namespace":runtime.namespace(),
                "driver":"local","operation":failure.operation,"payload":payload_name,"retryable":retryable,
                "cleanup":failure.cleanup.map(|outcome| json!({"operation":"delete","outcome":outcome}))}),
        });
    }
    Ok(json!({"status":"passed","bytes":bytes,"sha256":sha256,
        "reference_identity_sha256":hex(Sha256::digest(uri.as_bytes()))}))
}

const STORAGE_MARKER_TTL_SECONDS: i64 = 120;

async fn verify_shared_volume(
    runtime: &Runtime,
    local: &crate::external_payload::LocalStorage,
    namespace: &str,
) -> Result<Value> {
    let ns_hash = &hex(Sha256::digest(namespace.as_bytes()))[..16];
    let node_id = runtime.node_id.as_ref();
    let token = id();
    let marker_path = local
        .write_node_marker(node_id, &token)
        .await
        .map_err(super::external_transport::snapshot_error)?;
    let cache_key = format!("dw-native-vol:{ns_hash}:{node_id}");
    runtime
        .storage_markers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(cache_key, marker_path);
    let active = runtime
        .sync_storage_volume_markers(ns_hash, node_id, &token, STORAGE_MARKER_TTL_SECONDS)
        .await?;
    let active_ids: std::collections::HashSet<String> =
        active.iter().map(|entry| entry.node_id.clone()).collect();
    let mut missing_nodes = 0_i64;
    for peer in &active {
        if peer.node_id == node_id {
            continue;
        }
        let observed = local
            .read_node_marker(&peer.node_id)
            .await
            .map_err(super::external_transport::snapshot_error)?;
        if observed.as_deref() != Some(peer.token.as_str()) {
            missing_nodes += 1;
        }
    }
    local.prune_node_markers(&active_ids).await;
    let checked_nodes = active.len().max(1) as i64;
    if missing_nodes > 0 {
        return Err(diagnostic(
            "external_storage_volume_not_shared",
            "Multiple Server nodes on this database do not see the same local external payload volume. Mount one shared volume at the configured path on every node.",
            namespace,
            Some("local"),
            json!({
                "shared_volume": {
                    "status": "failed",
                    "checked_nodes": checked_nodes,
                    "missing_nodes": missing_nodes,
                }
            }),
        ));
    }
    // Also spot-check the latest live ready object registered under this root
    // so a split volume is still detected when a peer uploaded without running
    // POST /api/storage/test itself.
    let probe_reference = Reference {
        schema: REFERENCE_SCHEMA,
        reference_id: format!("ep_{}", id()),
        codec: "avro",
        size_bytes: 1,
        sha256: "0".repeat(64),
    };
    if let Ok(sample_uri) = local.uri_for(&probe_reference)
        && let Some(root_prefix) = sample_uri.split("/avro/").next()
        && let Some(latest) = runtime
            .latest_ready_payload_for_root(&format!("{root_prefix}/avro/"))
            .await?
        && !local
            .object_exists(&latest)
            .await
            .map_err(super::external_transport::snapshot_error)?
    {
        return Err(diagnostic(
            "external_storage_volume_not_shared",
            "A registered external payload object for this namespace is missing from this node's local volume. Mount one shared volume at the configured path on every node.",
            namespace,
            Some("local"),
            json!({
                "shared_volume": {
                    "status": "failed",
                    "checked_nodes": checked_nodes,
                    "missing_nodes": 1,
                }
            }),
        ));
    }
    Ok(json!({
        "status": "passed",
        "checked_nodes": checked_nodes,
    }))
}

pub(super) async fn storage_test(runtime: &Runtime, body: Value) -> Result<Value> {
    let body = request_fields(body);
    validate(&body, RULES)?;
    let namespace = runtime.namespace().to_owned();
    let metadata = runtime.describe_namespace(&namespace).await?;
    let policy = &metadata["external_payload_storage"];
    let configured = policy["driver"].as_str();
    let Some(driver) = body["driver"]
        .as_str()
        .or(configured)
        .filter(|driver| !driver.is_empty())
    else {
        return Err(diagnostic(
            "external_storage_not_configured",
            "External payload storage is not configured for this namespace.",
            &namespace,
            None,
            json!({}),
        ));
    };
    if policy["enabled"] == false {
        return Err(diagnostic(
            "external_storage_disabled",
            "External payload storage is disabled for this namespace.",
            &namespace,
            Some(driver),
            json!({}),
        ));
    }
    if Some(driver) != configured {
        return Err(diagnostic(
            "storage_driver_unavailable",
            "The requested external payload storage driver is not configured for this namespace.",
            &namespace,
            Some(driver),
            json!({"supported_diagnostic_drivers":["local"]}),
        ));
    }
    let unavailable = || {
        diagnostic(
            "storage_driver_unavailable",
            "The server can persist this storage policy, but the configured storage driver is not available in this runtime.",
            &namespace,
            Some(driver),
            json!({"configuration_error":null,"supported_diagnostic_drivers":["local","s3","gcs","azure","custom"]}),
        )
    };
    if driver != "local" {
        return Err(unavailable());
    }
    let local = super::external_transport::local(runtime)
        .await
        .map_err(|_| unavailable())?;
    // Validation accepted both sizes as integers.
    let size = |field: &str| body[field].as_i64().unwrap_or_default();
    let small = round_trip(runtime, &local, b's', size("small_payload_bytes"), "small_payload").await?;
    let large = round_trip(runtime, &local, b'l', size("large_payload_bytes"), "large_payload").await?;
    let shared_volume = verify_shared_volume(runtime, &local, &namespace).await?;
    Ok(
        json!({"status":"passed","namespace":namespace,"driver":driver,
        "small_payload":small,"large_payload":large,"shared_volume":shared_volume}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_volume_marker_key_fits_mysql_query_cache_column() {
        let ns_hash = &hex(Sha256::digest(b"default"))[..16];
        let node_id = id();
        let key = format!("dw-native-vol:{ns_hash}:{node_id}");
        assert!(
            key.len() <= 64,
            "dw_query_cache.key is varchar(64) on MySQL/MariaDB, got {} bytes: {key}",
            key.len()
        );
    }
}
