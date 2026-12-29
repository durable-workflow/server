//! Recoverable registry transitions for the development byte transport.
//! Provider bytes are written and deleted outside the cluster-wide write lock
//! (`Store::begin()`) and fenced via `writing`/`deleting` states under the
//! object lock (Server #2039). Completion admission/lease fencing remains separate.
use super::transaction::Transaction;
use super::{
    Result,
    backend::Backend,
    external_config::Quota,
    refuse,
    store::{Store, id, now},
};
use crate::external_payload::{REFERENCE_SCHEMA, Reference};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

pub(crate) struct RegisteredPayload {
    pub(super) reference: Reference,
    pub(super) uri: String,
}

enum StorageAdmission<'a> {
    Current(&'a crate::external_payload::LocalStorage),
    #[cfg(test)]
    LegacyTest,
}

/// What an upload rechecks before it registers and before it writes bytes,
/// as PHP's registry `beforeWrite` callbacks do (Server #951): pressure can
/// change while an admitted request's body is being read.
#[derive(Clone, Copy)]
pub(super) enum UploadGate<'a> {
    /// A payload a producer already admitted externalizes itself.
    Unchecked,
    /// An ordinary transport upload is new work: normal admission only.
    NewWork,
    /// A completion upload: its current lease, under normal or draining
    /// admission (the operator's reserve).
    Completion(&'a super::activity_completion_uploads::Context),
}

fn hash(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `upload_status` / `failure_code` marker while an object is being deleted
/// outside the cluster-wide write lock (Server #2039).
pub(super) const DELETING_STATUS: &str = "deleting";

/// Seconds before a `deleting` claim left by a crashed node may be retried by
/// another cleanup pass.
pub(super) const DELETING_LEASE_SECONDS: i64 = 300;

/// `storage_uri_sha256`.
pub(super) fn uri_hash(uri: &str) -> String {
    hash(uri)
}

/// The object lock bucket of a URI, PHP's fixed 256.
pub(super) fn object_bucket(uri: &str) -> i64 {
    i64::from(u16::from_str_radix(&hash(uri)[..4], 16).expect("digest hex")) % 256
}
fn mismatch() -> super::RuntimeError {
    refuse(
        StatusCode::UNPROCESSABLE_ENTITY,
        "external_payload_integrity_mismatch",
    )
}

/// An active node's shared-volume marker entry stored in `dw_query_cache`
/// (Server #2038).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StorageVolumeMarker {
    pub(crate) node_id: String,
    pub(crate) token: String,
}

/// The storage diagnostic step that failed, its classified failure, and
/// the outcome of deleting the written object afterwards, if attempted.
pub(crate) struct StorageStepFailure {
    pub(crate) operation: &'static str,
    pub(crate) error: crate::external_payload::SnapshotError,
    pub(crate) cleanup: Option<&'static str>,
}

impl<DB: Backend> Store<DB>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> Option<&'q str>: Encode<'q, DB>,
    for<'q> Option<DB::EncodedDocument>: Encode<'q, DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'r> i64: Decode<'r, DB>,
    usize: ColumnIndex<DB::Row>,
{
    pub(super) fn payload_row(row: &DB::Row) -> Result<RegisteredPayload> {
        if DB::string(row, "codec")? != "avro" { return Err(mismatch()); }
        Ok(RegisteredPayload {
            reference: Reference {
                schema: REFERENCE_SCHEMA,
                reference_id: DB::string(row, "id")?,
                codec: "avro",
                size_bytes: DB::number(row, "size_bytes")?,
                sha256: DB::string(row, "sha256")?,
            },
            uri: DB::string(row, "storage_uri")?,
        })
    }

    pub(super) fn match_payload(row: &DB::Row, expected: &Reference, uri: Option<&str>) -> Result<()> {
        let uri_mismatch = if let Some(uri) = uri {
            DB::string(row, "storage_uri")? != uri
        } else {
            false
        };
        if DB::string(row, "codec")? != expected.codec
            || DB::number(row, "size_bytes")? != expected.size_bytes
            || DB::string(row, "sha256")? != expected.sha256
            || uri_mismatch
        {
            return Err(mismatch());
        }
        Ok(())
    }

    /// Fixed lock cardinality matches PHP. The native engine transaction lock
    /// serializes initialization; an initialized bucket is locked by UPDATE
    /// before registry reads, including SQLite's writer admission.
    pub(super) async fn payload_object_lock(tx: &mut Transaction<'_, DB>, uri: &str) -> Result<()> {
        let bucket = object_bucket(uri);
        let exists = Self::scalar(
            "SELECT COUNT(*) FROM runtime_external_payload_object_locks WHERE bucket=$1",
        )
        .bind(bucket)
        .fetch_one(&mut **tx)
        .await?;
        if exists == 0 {
            Self::query("INSERT INTO runtime_external_payload_object_locks(bucket) VALUES ($1)")
                .bind(bucket)
                .execute(&mut **tx)
                .await?;
        }
        Self::query(
            "UPDATE runtime_external_payload_object_locks SET bucket=bucket WHERE bucket=$1",
        )
        .bind(bucket)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Whether any namespace currently has a deletion in flight for this
    /// content-addressed URI (either an expired upload or a committed retention
    /// deletion). Uploads and diagnostics refuse retryably while true so they
    /// never race an active unlink of the same file.
    async fn deletion_in_flight(
        tx: &mut Transaction<'_, DB>,
        uri_hash: &str,
        uri: &str,
    ) -> Result<bool> {
        let deleting_uploads = Self::scalar(
            "SELECT COUNT(*) FROM runtime_external_payloads WHERE storage_uri_sha256=$1 AND storage_uri=$2 AND upload_status=$3",
        )
        .bind(uri_hash)
        .bind(uri)
        .bind(DELETING_STATUS)
        .fetch_one(&mut **tx)
        .await?;
        if deleting_uploads > 0 {
            return Ok(true);
        }
        let deleting_retained = Self::scalar(
            "SELECT COUNT(*) FROM dw_external_payload_deletions WHERE storage_uri_sha256=$1 AND storage_uri=$2 AND failure_code=$3",
        )
        .bind(uri_hash)
        .bind(uri)
        .bind(DELETING_STATUS)
        .fetch_one(&mut **tx)
        .await?;
        Ok(deleting_retained > 0)
    }

    /// Deletes a diagnostic object outside the cluster-wide write lock while
    /// fencing concurrent uploads of the same content-addressed URI. Returns
    /// `Ok(None)` when a registered payload owns the object.
    async fn delete_unregistered_diagnostic(
        &self,
        local: &crate::external_payload::LocalStorage,
        reference: &Reference,
        uri: &str,
        uri_hash: &str,
    ) -> Result<Option<std::result::Result<(), crate::external_payload::SnapshotError>>> {
        let fence_id = {
            let mut tx = self.begin().await?;
            Self::payload_object_lock(&mut tx, uri).await?;
            let registered = Self::scalar(
                "SELECT COUNT(*) FROM runtime_external_payloads WHERE storage_uri_sha256=$1 AND storage_uri=$2",
            )
            .bind(uri_hash)
            .bind(uri)
            .fetch_one(&mut *tx)
            .await?
                > 0;
            if registered {
                tx.commit().await?;
                return Ok(None);
            }
            let fence_id = id();
            let fence_ns = format!("__storage_test__:{fence_id}");
            let policy = serde_json::json!({
                "driver": "local",
                "enabled": true,
                "config": { "uri": format!("file://{}", local.canonical_root().display()) }
            });
            let at = now();
            Self::query(
                "INSERT INTO dw_external_payload_deletions(id,namespace,storage_uri,storage_uri_sha256,storage_policy,attempts,failure_code,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,1,$6,$7,$8)",
            )
            .bind(&fence_id)
            .bind(&fence_ns)
            .bind(uri)
            .bind(uri_hash)
            .bind(policy.to_string())
            .bind(DELETING_STATUS)
            .bind(DB::bind_time(at))
            .bind(DB::bind_time(at))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            fence_id
        };
        let outcome = local.delete(reference).await;
        let mut tx = self.begin().await?;
        Self::payload_object_lock(&mut tx, uri).await?;
        Self::query("DELETE FROM dw_external_payload_deletions WHERE id=$1")
            .bind(&fence_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(outcome))
    }

    /// The storage diagnostic's write, read and delete of a generated object,
    /// executed outside the cluster-wide write lock (Server #2039). Local
    /// objects are content-addressed, so a registered payload with the same
    /// bytes keeps its object: the diagnostic deletes only an object nothing
    /// references.
    ///
    /// A storage refusal names the step it happened at (Server #589). When the
    /// read fails after a write, the unreferenced object is still deleted once;
    /// that cleanup's outcome is reported beside the read failure, never in
    /// its place.
    pub(super) async fn storage_test_round_trip(
        &self,
        local: &crate::external_payload::LocalStorage,
        reference: Reference,
        payload: Vec<u8>,
        max_bytes: u64,
        workers: std::sync::Arc<tokio::sync::Semaphore>,
    ) -> Result<std::result::Result<(), StorageStepFailure>> {
        use super::external_transport::snapshot_error;
        let uri = local.uri_for(&reference).map_err(snapshot_error)?;
        let uri_hash = hash(&uri);
        let snapshot = crate::external_payload::capture(
            std::io::Cursor::new(payload),
            reference.clone(),
            max_bytes,
            std::env::temp_dir(),
            workers.clone(),
        )
        .await
        .map_err(snapshot_error)?;
        {
            let mut tx = self.begin_read().await?;
            if Self::deletion_in_flight(&mut tx, &uri_hash, &uri).await? {
                return Err(refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "external_payload_unavailable",
                ));
            }
            tx.rollback().await?;
        }
        let failure = |operation, error, cleanup| Ok(Err(StorageStepFailure { operation, error, cleanup }));
        if let Err(error) = local.put(reference.clone(), snapshot).await {
            return failure("put", error, None);
        }
        // Fetch verifies the stored size and digest against the reference.
        if let Err(error) = local
            .fetch(reference.clone(), &uri, max_bytes, std::env::temp_dir(), workers)
            .await
        {
            let cleanup = match self
                .delete_unregistered_diagnostic(local, &reference, &uri, &uri_hash)
                .await?
            {
                None => None,
                Some(Ok(())) => Some("deleted"),
                Some(Err(_)) => Some("failed"),
            };
            return failure("get", error, cleanup);
        }
        if let Some(Err(error)) = self
            .delete_unregistered_diagnostic(local, &reference, &uri, &uri_hash)
            .await?
        {
            return failure("delete", error, None);
        }
        Ok(Ok(()))
    }

    /// The caller commits this writing row before any provider effect. A retry
    /// keeps the existing ID, ready status and retained ownership; abandoned
    /// unclaimed retries renew only their upload expiry, matching PHP.
    #[cfg(test)]
    pub(super) async fn prepare_external_upload(
        &self,
        expected: &Reference,
        uri: &str,
        expires: DateTime<Utc>,
    ) -> Result<Reference> {
        self.prepare_external_upload_with_quota(expected, uri, expires, Quota::default())
            .await
    }

    pub(super) async fn upload_external_local(
        &self,
        local: crate::external_payload::LocalStorage,
        expected: Reference,
        snapshot: crate::external_payload::Snapshot,
        expires: DateTime<Utc>,
        quota: Quota,
    ) -> Result<Reference> {
        self.upload_external_local_guarded(local, expected, snapshot, expires, quota, UploadGate::Unchecked)
            .await
    }

    /// An ordinary transport upload, refused if storage pressure began while
    /// its body was read.
    pub(super) async fn upload_external_transport(
        &self,
        local: crate::external_payload::LocalStorage,
        expected: Reference,
        snapshot: crate::external_payload::Snapshot,
        expires: DateTime<Utc>,
        quota: Quota,
    ) -> Result<Reference> {
        self.upload_external_local_guarded(local, expected, snapshot, expires, quota, UploadGate::NewWork)
            .await
    }

    /// The storage admission half of an upload gate.
    pub(super) fn require_upload_admission(&self, gate: UploadGate<'_>) -> Result<()> {
        if matches!(gate, UploadGate::Unchecked) {
            return Ok(());
        }
        let snapshot = self.storage_admission.snapshot();
        let admitted = match gate {
            UploadGate::NewWork => snapshot.accepts_new_work(),
            _ => snapshot.accepts_leased_work(),
        };
        if admitted { Ok(()) } else { Err(super::storage_admission::paused(&snapshot, false)) }
    }

    async fn recheck_upload(&self, tx: &mut Transaction<'_, DB>, gate: UploadGate<'_>) -> Result<()> {
        self.require_upload_admission(gate)?;
        if let UploadGate::Completion(context) = gate {
            self.completion_upload_lease(tx, context).await?;
        }
        Ok(())
    }

    pub(super) async fn upload_external_local_guarded(
        &self,
        local: crate::external_payload::LocalStorage,
        expected: Reference,
        snapshot: crate::external_payload::Snapshot,
        expires: DateTime<Utc>,
        quota: Quota,
        gate: UploadGate<'_>,
    ) -> Result<Reference> {
        let uri = local
            .uri_for(&expected)
            .map_err(super::external_transport::snapshot_error)?;
        self.require_upload_admission(gate)?;
        let reference = self
            .prepare_external_upload_admitted(&expected, &uri, expires, quota, StorageAdmission::Current(&local))
            .await?;
        self.finish_external_local_upload(reference, &uri, snapshot, gate).await
    }

    /// The committed registration is the authority for a previously admitted
    /// write, including when the namespace policy changes between phases.
    /// Bytes are written outside the cluster-wide write lock, then rechecked
    /// under the object lock before the row becomes `ready` (Server #2039).
    async fn finish_external_local_upload(
        &self,
        reference: Reference,
        uri: &str,
        snapshot: crate::external_payload::Snapshot,
        gate: UploadGate<'_>,
    ) -> Result<Reference> {
        let (binding, local) = {
            let mut tx = self.begin_read().await?;
            let admitted = Self::query(
                "SELECT storage_binding,upload_status FROM runtime_external_payloads WHERE id=$1 AND namespace=$2 AND storage_uri=$3",
            )
            .bind(&reference.reference_id)
            .bind(self.namespace.as_ref())
            .bind(uri)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(super::external_storage_binding::unavailable)?;
            let status = DB::string(&admitted, "upload_status")?;
            if status != "writing" && status != "ready" {
                return Err(refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "external_payload_unavailable",
                ));
            }
            let encoded = DB::optional_string(&admitted, "storage_binding")?
                .ok_or_else(super::external_storage_binding::unavailable)?;
            let binding = crate::external_payload::StorageBinding::decode_stored(
                &encoded,
                self.namespace.as_ref(),
                &reference,
                uri,
            )
            .ok_or_else(super::external_storage_binding::unavailable)?;
            self.recheck_upload(&mut tx, gate).await?;
            tx.rollback().await?;
            let local = binding
                .storage()
                .await
                .map_err(super::external_storage_binding::storage_failure)?;
            (binding, local)
        };
        local
            .put(reference.clone(), snapshot)
            .await
            .map_err(super::external_transport::snapshot_error)?;
        let mut tx = self.begin().await?;
        Self::payload_object_lock(&mut tx, uri).await?;
        let existing = Self::query(
            "SELECT * FROM runtime_external_payloads WHERE id=$1 AND namespace=$2 AND storage_uri=$3",
        )
        .bind(&reference.reference_id)
        .bind(self.namespace.as_ref())
        .bind(uri)
        .fetch_optional(&mut *tx)
        .await?;
        match existing {
            Some(row) if matches!(DB::string(&row, "upload_status")?.as_str(), "writing" | "ready") => {
                self.recheck_upload(&mut tx, gate).await?;
                Self::match_payload(&row, &reference, Some(uri))?;
                Self::query("UPDATE runtime_external_payloads SET upload_status='ready',updated_at=$1 WHERE id=$2 AND namespace=$3")
                    .bind(DB::bind_time(now()))
                    .bind(&reference.reference_id)
                    .bind(self.namespace.as_ref())
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                Ok(reference)
            }
            Some(row) if DB::string(&row, "upload_status")? == DELETING_STATUS => {
                // Expired-upload cleanup claimed this row while our slow put was
                // in flight. Flip it back to `writing` (keeping its expired
                // deadline) so cleanup's Phase 2 leaves it for the next pass to
                // delete any bytes we just wrote.
                Self::query("UPDATE runtime_external_payloads SET upload_status='writing',updated_at=$1 WHERE id=$2 AND namespace=$3")
                    .bind(DB::bind_time(now()))
                    .bind(&reference.reference_id)
                    .bind(self.namespace.as_ref())
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                Err(refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "external_payload_unavailable",
                ))
            }
            Some(_) => Err(refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "external_payload_unavailable",
            )),
            None => {
                // Cleanup removed our expired row while `local.put()` ran. If
                // nothing else owns this content-addressed URI, record a pending
                // deletion so cleanup can find and reclaim the bytes we wrote.
                let uri_hash = hash(uri);
                let owners = Self::scalar(
                    "SELECT COUNT(*) FROM runtime_external_payloads WHERE storage_uri_sha256=$1 AND storage_uri=$2",
                )
                .bind(&uri_hash)
                .bind(uri)
                .fetch_one(&mut *tx)
                .await?;
                if owners == 0 {
                    let already_pending = Self::scalar(
                        "SELECT COUNT(*) FROM dw_external_payload_deletions WHERE namespace=$1 AND storage_uri_sha256=$2",
                    )
                    .bind(self.namespace.as_ref())
                    .bind(&uri_hash)
                    .fetch_one(&mut *tx)
                    .await?;
                    if already_pending == 0 {
                        let at = now();
                        Self::query(
                            "INSERT INTO dw_external_payload_deletions(id,namespace,storage_uri,storage_uri_sha256,storage_policy,attempts,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,0,$6,$7)",
                        )
                        .bind(id())
                        .bind(self.namespace.as_ref())
                        .bind(uri)
                        .bind(&uri_hash)
                        .bind(binding.deletion_policy().to_string())
                        .bind(DB::bind_time(at))
                        .bind(DB::bind_time(at))
                        .execute(&mut *tx)
                        .await?;
                        tx.commit().await?;
                    }
                }
                Err(super::external_storage_binding::unavailable())
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn prepare_external_upload_with_quota(
        &self,
        expected: &Reference,
        uri: &str,
        expires: DateTime<Utc>,
        quota: Quota,
    ) -> Result<Reference> {
        self.prepare_external_upload_admitted(expected, uri, expires, quota, StorageAdmission::LegacyTest).await
    }

    async fn prepare_external_upload_admitted(
        &self, expected: &Reference, uri: &str, expires: DateTime<Utc>, quota: Quota, admission: StorageAdmission<'_>,
    ) -> Result<Reference> {
        let value = serde_json::to_value(expected)?;
        if !Reference::validate(&value).is_ok_and(|canonical| canonical == *expected)
            || uri.is_empty()
        {
            return Err(mismatch());
        }
        let resolved = match admission {
            StorageAdmission::Current(local) => Some(
                self.resolve_admitted_storage_binding(local, expected, uri)
                    .await?,
            ),
            #[cfg(test)]
            StorageAdmission::LegacyTest => None,
        };
        let mut tx = self.begin().await?;
        let binding = match resolved {
            Some((policy, generation, binding)) => {
                Self::confirm_admitted_storage_binding(
                    &mut tx,
                    self.namespace.as_ref(),
                    &policy,
                    generation,
                )
                .await?;
                Some(binding)
            }
            None => None,
        };
        Self::payload_object_lock(&mut tx, uri).await?;
        let uri_hash = hash(uri);
        if Self::deletion_in_flight(&mut tx, &uri_hash, uri).await? {
            return Err(refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "external_payload_unavailable",
            ));
        }
        let existing = Self::query(
            "SELECT * FROM runtime_external_payloads WHERE namespace=$1 AND storage_uri_sha256=$2",
        )
        .bind(self.namespace.as_ref())
        .bind(&uri_hash)
        .fetch_optional(&mut *tx)
        .await?;
        let timestamp = now();
        let reference = if let Some(row) = existing {
            Self::match_payload(&row, expected, Some(uri))?;
            if binding.is_some() {
                let stored = DB::optional_string(&row, "storage_binding")?;
                let registered = Self::payload_row(&row)?;
                Self::retained_storage_binding(&mut tx, self.namespace.as_ref(), &registered.reference, uri, stored.as_deref()).await?;
            }
            let status = DB::string(&row, "upload_status")?;
            if status != "ready" && status != "writing" {
                return Err(refuse(StatusCode::CONFLICT, "external_payload_unavailable"));
            }
            if DB::optional_instant(&row, "retained_at")?.is_none() {
                Self::query("UPDATE runtime_external_payloads SET expires_at=$1,updated_at=$2 WHERE id=$3 AND namespace=$4")
                    .bind(DB::bind_time(expires)).bind(DB::bind_time(timestamp))
                    .bind(DB::string(&row, "id")?).bind(self.namespace.as_ref()).execute(&mut *tx).await?;
            }
            Self::payload_row(&row)?.reference
        } else {
            if quota.bytes.is_some() || quota.objects.is_some() {
                Self::query("UPDATE workflow_namespaces SET name=name WHERE name=$1")
                    .bind(self.namespace.as_ref())
                    .execute(&mut *tx)
                    .await?;
                if Self::scalar("SELECT COUNT(*) FROM workflow_namespaces WHERE name=$1")
                    .bind(self.namespace.as_ref())
                    .fetch_one(&mut *tx)
                    .await?
                    == 0
                {
                    return Err(refuse(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "external_payload_namespace_quota_unavailable",
                    ));
                }
                let objects = Self::scalar(
                    "SELECT COUNT(*) FROM runtime_external_payloads WHERE namespace=$1",
                )
                .bind(self.namespace.as_ref())
                .fetch_one(&mut *tx)
                .await?;
                let bytes = Self::scalar(DB::EXTERNAL_PAYLOAD_BYTES)
                    .bind(self.namespace.as_ref())
                    .fetch_one(&mut *tx)
                    .await?;
                if quota.objects.is_some_and(|limit| objects >= limit) {
                    return Err(refuse(
                        StatusCode::TOO_MANY_REQUESTS,
                        "external_payload_namespace_objects_exhausted",
                    ));
                }
                if quota
                    .bytes
                    .is_some_and(|limit| expected.size_bytes > limit.saturating_sub(bytes.max(0)))
                {
                    return Err(refuse(
                        StatusCode::TOO_MANY_REQUESTS,
                        "external_payload_namespace_bytes_exhausted",
                    ));
                }
            }
            let reference = Reference {
                reference_id: format!("ep_{}", id()),
                ..expected.clone()
            };
            let encoded = match binding.as_ref() {
                Some(binding) => Some(binding.encode().ok_or_else(super::external_storage_binding::unavailable)?),
                None => None,
            };
            Self::query("INSERT INTO runtime_external_payloads(id,namespace,storage_uri,storage_uri_sha256,codec,sha256,size_bytes,upload_status,retained_at,expires_at,last_fetched_at,created_at,updated_at,storage_binding) VALUES ($1,$2,$3,$4,$5,$6,$7,'writing',NULL,$8,NULL,$9,$10,$11)")
                .bind(&reference.reference_id).bind(self.namespace.as_ref()).bind(uri).bind(&uri_hash)
                .bind(reference.codec).bind(&reference.sha256).bind(reference.size_bytes)
                .bind(DB::bind_time(expires)).bind(DB::bind_time(timestamp)).bind(DB::bind_time(timestamp))
                .bind(encoded.as_deref())
                .execute(&mut *tx).await?;
            reference
        };
        tx.commit().await?;
        Ok(reference)
    }

    /// Call after a provider write, while retaining its object lock. A failed
    /// transaction rolls back promotion, leaving the precommitted writing row.
    #[cfg(test)]
    pub(super) async fn promote_external_upload(
        &self,
        tx: &mut Transaction<'_, DB>,
        expected: &Reference,
        uri: &str,
    ) -> Result<()> {
        let row =
            Self::query("SELECT * FROM runtime_external_payloads WHERE id=$1 AND namespace=$2")
                .bind(&expected.reference_id)
                .bind(self.namespace.as_ref())
                .fetch_optional(&mut **tx)
                .await?
                .ok_or_else(|| {
                    refuse(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "external_payload_unavailable",
                    )
                })?;
        Self::match_payload(&row, expected, Some(uri))?;
        Self::query("UPDATE runtime_external_payloads SET upload_status='ready',updated_at=$1 WHERE id=$2 AND namespace=$3")
            .bind(DB::bind_time(now())).bind(&expected.reference_id).bind(self.namespace.as_ref())
            .execute(&mut **tx).await?;
        Ok(())
    }

    /// Metadata/namespace checks precede any provider read. Fetch does not claim
    /// retained ownership, renew expiry or rebase a missing original deadline.
    pub(super) async fn external_payload_for_fetch(
        &self,
        expected: &Reference,
    ) -> Result<RegisteredPayload> {
        if !Reference::validate(&serde_json::to_value(expected)?)
            .is_ok_and(|canonical| canonical == *expected)
        {
            return Err(mismatch());
        }
        let row = Self::query("SELECT * FROM runtime_external_payloads WHERE id=$1 AND namespace=$2 AND upload_status='ready'")
            .bind(&expected.reference_id).bind(self.namespace.as_ref()).fetch_optional(&self.pool).await?
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "external_payload_not_found"))?;
        if DB::optional_instant(&row, "retained_at")?.is_none()
            && DB::optional_instant(&row, "expires_at")?.is_some_and(|expires| expires < now())
        {
            return Err(refuse(StatusCode::GONE, "external_payload_expired"));
        }
        Self::match_payload(&row, expected, None)?;
        Self::payload_row(&row)
    }

    pub(super) async fn claim_external_in(
        &self,
        tx: &mut Transaction<'_, DB>,
        expected: &Reference,
        uri: &str,
    ) -> Result<()> {
        Self::claim_external_for(tx, self.namespace.as_ref(), expected, uri).await
    }

    /// `claim_external_in` for a transaction step that names its namespace.
    pub(super) async fn claim_external_for(
        tx: &mut Transaction<'_, DB>,
        namespace: &str,
        expected: &Reference,
        uri: &str,
    ) -> Result<()> {
        Self::payload_object_lock(tx, uri).await?;
        let row = Self::query("SELECT * FROM runtime_external_payloads WHERE id=$1 AND namespace=$2 AND upload_status='ready'")
            .bind(&expected.reference_id).bind(namespace).fetch_optional(&mut **tx).await?
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "external_payload_not_found"))?;
        Self::match_payload(&row, expected, Some(uri))?;
        let timestamp = now();
        if DB::optional_instant(&row, "retained_at")?.is_none()
            && DB::optional_instant(&row, "expires_at")?.is_some_and(|expires| expires < timestamp)
        {
            return Err(refuse(StatusCode::GONE, "external_payload_expired"));
        }
        Self::query("UPDATE runtime_external_payloads SET retained_at=COALESCE(retained_at,$1),expires_at=NULL,last_fetched_at=$2,updated_at=$3 WHERE id=$4 AND namespace=$5")
            .bind(DB::bind_time(timestamp)).bind(DB::bind_time(timestamp)).bind(DB::bind_time(timestamp))
            .bind(&expected.reference_id).bind(namespace).execute(&mut **tx).await?;
        Ok(())
    }

    /// Claims the reference in a transaction of its own, for a request
    /// that records nothing else.
    pub(super) async fn claim_external(&self, prepared: &super::external_resolution::PreparedExternal) -> Result<()> {
        let mut tx = self.begin().await?;
        self.claim_external_in(&mut tx, &prepared.reference, &prepared.uri).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn mark_external_fetched(&self, expected: &Reference) -> Result<()> {
        let mut tx = self.begin().await?;
        let timestamp = now();
        Self::query("UPDATE runtime_external_payloads SET last_fetched_at=$1,updated_at=$2 WHERE id=$3 AND namespace=$4 AND upload_status='ready'")
            .bind(DB::bind_time(timestamp)).bind(DB::bind_time(timestamp))
            .bind(&expected.reference_id).bind(self.namespace.as_ref()).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Registers this node's shared-volume marker in `dw_query_cache`, prunes
    /// expired markers from nodes that are gone, and returns all currently
    /// active markers for this namespace (Server #2038).
    pub(super) async fn sync_storage_volume_markers(
        &self,
        namespace_hash: &str,
        node_id: &str,
        token: &str,
        ttl_seconds: i64,
    ) -> Result<Vec<StorageVolumeMarker>> {
        let prefix = format!("dw-native-vol:{namespace_hash}:");
        let own_key = format!("{prefix}{node_id}");
        let now_secs = now().timestamp();
        let expiration = now_secs + ttl_seconds.max(1);
        let payload = serde_json::json!({
            "node_id": node_id,
            "token": token,
            "namespace": self.namespace.as_ref(),
        })
        .to_string();
        let mut tx = self.begin().await?;
        Self::query(DB::QUERY_CACHE_PUT)
            .bind(&own_key)
            .bind(&payload)
            .bind(expiration)
            .execute(&mut *tx)
            .await?;
        let mut after = prefix.clone();
        let mut active = Vec::new();
        let mut expired_keys = Vec::new();
        loop {
            let rows = Self::query(DB::QUERY_CACHE_PAGE)
                .bind(&after)
                .fetch_all(&mut *tx)
                .await?;
            if rows.is_empty() {
                break;
            }
            let mut reached_end = false;
            for row in &rows {
                let key = DB::string(row, "key")?;
                if !key.starts_with(&prefix) {
                    reached_end = true;
                    break;
                }
                after = key.clone();
                let exp = DB::number(row, "expiration")?;
                if exp <= now_secs {
                    expired_keys.push(key);
                    continue;
                }
                let raw = DB::string(row, "value")?;
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw)
                    && let (Some(peer_id), Some(peer_token)) = (
                        parsed["node_id"].as_str(),
                        parsed["token"].as_str(),
                    )
                {
                    active.push(StorageVolumeMarker {
                        node_id: peer_id.to_owned(),
                        token: peer_token.to_owned(),
                    });
                }
            }
            if reached_end || rows.len() < 64 {
                break;
            }
        }
        for key in expired_keys {
            Self::query(DB::QUERY_CACHE_DELETE)
                .bind(&key)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(active)
    }

    /// Removes this node's shared-volume markers from `dw_query_cache` on clean
    /// shutdown (Server #2038).
    pub(super) async fn clear_storage_volume_markers(&self, keys: &[String]) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let mut tx = self.begin().await?;
        for key in keys {
            Self::query(DB::QUERY_CACHE_DELETE)
                .bind(key)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Returns the most recently updated live `ready` payload in this namespace
    /// whose `storage_uri` falls under `root_uri_prefix`, if any (Server #2038).
    pub(super) async fn latest_ready_payload_for_root(
        &self,
        root_uri_prefix: &str,
    ) -> Result<Option<Reference>> {
        let rows = Self::query(
            "SELECT id,codec,sha256,size_bytes,storage_uri FROM runtime_external_payloads \
             WHERE namespace=$1 AND upload_status='ready' AND (retained_at IS NOT NULL OR expires_at IS NULL OR expires_at>$2) \
             ORDER BY updated_at DESC,id DESC LIMIT 16",
        )
        .bind(self.namespace.as_ref())
        .bind(DB::bind_time(now()))
        .fetch_all(&self.pool)
        .await?;
        for row in rows {
            let uri = DB::string(&row, "storage_uri")?;
            if uri.starts_with(root_uri_prefix) {
                return Ok(Some(Self::payload_row(&row)?.reference));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external_payload::{LocalStorage, capture};
    use sqlx::{Row, Sqlite};
    use std::{
        io::{Cursor, Read},
        sync::Arc,
    };
    use tokio::sync::Semaphore;

    fn expected(bytes: &[u8]) -> Reference {
        Reference {
            schema: REFERENCE_SCHEMA,
            reference_id: "ep_01J00000000000000000000000".into(),
            codec: "avro",
            size_bytes: bytes.len() as i64,
            sha256: Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        }
    }
    fn reason(error: super::super::RuntimeError) -> &'static str {
        match error {
            super::super::RuntimeError::Refused { reason, .. } => reason,
            _ => panic!("unexpected error"),
        }
    }

    #[tokio::test]
    async fn a_policy_move_before_admission_refuses_the_cached_root_before_any_provider_write() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::<Sqlite>::new(super::super::sqlite::open(temp.path().join("db.sqlite").to_str().unwrap()).await.unwrap());
        store.initialize_namespace_registry().await.unwrap();
        let root = temp.path().join("original");
        let local = LocalStorage::open(root.clone()).await.unwrap();
        store.set_external_policy("default", serde_json::json!({"driver":"local","enabled":true,"config":{"uri":format!("file://{}",root.display())}})).await.unwrap();
        let replacement = temp.path().join("replacement");
        LocalStorage::open(replacement.clone()).await.unwrap();
        store.set_external_policy("default", serde_json::json!({"driver":"local","enabled":true,"config":{"uri":format!("file://{}",replacement.display())}})).await.unwrap();
        let bytes = b"cached provider root is no longer admitted";
        let metadata = expected(bytes);
        let snapshot = capture(Cursor::new(bytes.to_vec()), metadata.clone(), 100, temp.path().into(), Arc::new(Semaphore::new(1))).await.unwrap();
        let error = store.upload_external_local(local, metadata.clone(), snapshot, now()+chrono::Duration::seconds(60), Quota::default()).await.unwrap_err();
        assert_eq!(reason(error), "external_payload_storage_binding_unavailable");
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runtime_external_payloads").fetch_one(&store.pool).await.unwrap();
        assert_eq!(count, 0);
        assert!(!root.join("avro").exists());
        assert!(!replacement.join("avro").exists());
        store.pool.close().await;
    }

    #[tokio::test]
    async fn a_committed_write_finishes_at_its_original_root_after_disable_or_move() {
        for disabled in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let store = Store::<Sqlite>::new(super::super::sqlite::open(temp.path().join("db.sqlite").to_str().unwrap()).await.unwrap());
            store.initialize_namespace_registry().await.unwrap();
            let root = temp.path().join("original");
            let local = LocalStorage::open(root.clone()).await.unwrap();
            store.set_external_policy("default", serde_json::json!({"driver":"local","enabled":true,"config":{"uri":format!("file://{}",root.display())}})).await.unwrap();
            let bytes = b"write admitted before policy change";
            let metadata = expected(bytes);
            let uri = local.uri_for(&metadata).unwrap();
            let reference = store.prepare_external_upload_admitted(&metadata, &uri, now()+chrono::Duration::seconds(60), Quota::default(), StorageAdmission::Current(&local)).await.unwrap();
            let original: String = sqlx::query_scalar("SELECT storage_binding FROM runtime_external_payloads").fetch_one(&store.pool).await.unwrap();
            let replacement = temp.path().join("replacement");
            store.set_external_policy("default", if disabled { serde_json::json!({"driver":"local","enabled":false}) } else { serde_json::json!({"driver":"local","enabled":true,"config":{"uri":format!("file://{}",replacement.display())}}) }).await.unwrap();
            let snapshot = capture(Cursor::new(bytes.to_vec()), reference.clone(), 100, temp.path().into(), Arc::new(Semaphore::new(1))).await.unwrap();
            assert_eq!(store.finish_external_local_upload(reference.clone(), &uri, snapshot, UploadGate::Unchecked).await.unwrap(), reference);
            let row: (String, String) = sqlx::query_as("SELECT upload_status,storage_binding FROM runtime_external_payloads").fetch_one(&store.pool).await.unwrap();
            assert_eq!(row, ("ready".into(), original));
            assert!(root.join("avro").exists());
            assert!(!replacement.exists());
            store.pool.close().await;
        }
    }

    #[tokio::test]
    async fn an_original_root_lost_after_write_admission_is_not_recreated() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::<Sqlite>::new(super::super::sqlite::open(temp.path().join("db.sqlite").to_str().unwrap()).await.unwrap());
        store.initialize_namespace_registry().await.unwrap();
        let root = temp.path().join("original");
        let local = LocalStorage::open(root.clone()).await.unwrap();
        store.set_external_policy("default", serde_json::json!({"driver":"local","enabled":true,"config":{"uri":format!("file://{}",root.display())}})).await.unwrap();
        let bytes = b"original provider is offline";
        let metadata = expected(bytes);
        let uri = local.uri_for(&metadata).unwrap();
        let reference = store.prepare_external_upload_admitted(&metadata, &uri, now()+chrono::Duration::seconds(60), Quota::default(), StorageAdmission::Current(&local)).await.unwrap();
        std::fs::remove_dir(&root).unwrap();
        let snapshot = capture(Cursor::new(bytes.to_vec()), reference.clone(), 100, temp.path().into(), Arc::new(Semaphore::new(1))).await.unwrap();
        assert_eq!(reason(store.finish_external_local_upload(reference, &uri, snapshot, UploadGate::Unchecked).await.unwrap_err()), "external_payload_storage_binding_unavailable");
        assert!(!root.exists());
        let status: String = sqlx::query_scalar("SELECT upload_status FROM runtime_external_payloads").fetch_one(&store.pool).await.unwrap();
        assert_eq!(status, "writing");
        store.pool.close().await;
    }

    #[tokio::test]
    async fn writing_row_survives_failed_promotion_and_same_id_retry_recovers_exact_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::<Sqlite>::new(
            super::super::sqlite::open(temp.path().join("db.sqlite").to_str().unwrap())
                .await
                .unwrap(),
        );
        let local = LocalStorage::open(temp.path().join("objects"))
            .await
            .unwrap();
        let bytes = b"original encoded string";
        let metadata = expected(bytes);
        let uri = local.uri_for(&metadata).unwrap();
        let deadline = now() + chrono::Duration::seconds(60);
        let reference = store
            .prepare_external_upload(&metadata, &uri, deadline)
            .await
            .unwrap();
        std::fs::write(temp.path().join("objects/avro"), b"provider unavailable").unwrap();
        let snapshot = capture(
            Cursor::new(bytes.to_vec()),
            reference.clone(),
            100,
            temp.path().into(),
            Arc::new(Semaphore::new(1)),
        )
        .await
        .unwrap();
        assert!(local.put(reference.clone(), snapshot).await.is_err());
        let writing: String =
            sqlx::query_scalar("SELECT upload_status FROM runtime_external_payloads")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(writing, "writing");
        std::fs::remove_file(temp.path().join("objects/avro")).unwrap();
        assert_eq!(
            reason(
                store
                    .external_payload_for_fetch(&reference)
                    .await
                    .err()
                    .unwrap()
            ),
            "external_payload_not_found"
        );
        let mut tx = store.begin().await.unwrap();
        Store::<Sqlite>::payload_object_lock(&mut tx, &uri)
            .await
            .unwrap();
        let snapshot = capture(
            Cursor::new(bytes.to_vec()),
            reference.clone(),
            100,
            temp.path().into(),
            Arc::new(Semaphore::new(1)),
        )
        .await
        .unwrap();
        local.put(reference.clone(), snapshot).await.unwrap();
        store
            .promote_external_upload(&mut tx, &reference, &uri)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        let row = sqlx::query(
            "SELECT upload_status,expires_at,retained_at FROM runtime_external_payloads",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(row.get::<String, _>("upload_status"), "writing");
        assert!(row.get::<Option<String>, _>("retained_at").is_none());
        assert_eq!(
            row.get::<String, _>("expires_at"),
            <Sqlite as Backend>::bind_time(deadline)
        );
        assert_eq!(
            store
                .prepare_external_upload(&metadata, &uri, deadline)
                .await
                .unwrap(),
            reference
        );
        let mut tx = store.begin().await.unwrap();
        Store::<Sqlite>::payload_object_lock(&mut tx, &uri)
            .await
            .unwrap();
        store
            .promote_external_upload(&mut tx, &reference, &uri)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let registered = store.external_payload_for_fetch(&reference).await.unwrap();
        let mut snapshot = local
            .fetch(
                registered.reference,
                &registered.uri,
                100,
                temp.path().into(),
                Arc::new(Semaphore::new(1)),
            )
            .await
            .unwrap();
        let mut observed = Vec::new();
        snapshot.read_to_end(&mut observed).unwrap();
        assert_eq!(observed, bytes);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM runtime_external_payloads")
                .fetch_one(&store.pool)
                .await
                .unwrap(),
            1
        );
        store.close().await;
    }

    #[tokio::test]
    async fn namespace_metadata_expiry_and_retained_retries_preserve_original_ownership() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::<Sqlite>::new(
            super::super::sqlite::open(temp.path().join("db.sqlite").to_str().unwrap())
                .await
                .unwrap(),
        );
        let metadata = expected(b"one");
        let uri = "file:///owned/avro/content";
        let reference = store
            .prepare_external_upload(&metadata, uri, now() + chrono::Duration::seconds(60))
            .await
            .unwrap();
        let other = store
            .in_namespace("other")
            .prepare_external_upload(&metadata, uri, now() + chrono::Duration::seconds(60))
            .await
            .unwrap();
        assert_ne!(other.reference_id, reference.reference_id);
        let mut tx = store.begin().await.unwrap();
        Store::<Sqlite>::payload_object_lock(&mut tx, uri)
            .await
            .unwrap();
        store
            .promote_external_upload(&mut tx, &reference, uri)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            reason(
                store
                    .in_namespace("other")
                    .external_payload_for_fetch(&reference)
                    .await
                    .err()
                    .unwrap()
            ),
            "external_payload_not_found"
        );
        let mut conflicting = reference.clone();
        conflicting.size_bytes += 1;
        assert_eq!(
            reason(
                store
                    .external_payload_for_fetch(&conflicting)
                    .await
                    .err()
                    .unwrap()
            ),
            "external_payload_integrity_mismatch"
        );
        assert_eq!(
            reason(
                store
                    .prepare_external_upload(&conflicting, uri, now())
                    .await
                    .err()
                    .unwrap()
            ),
            "external_payload_integrity_mismatch"
        );
        sqlx::query("UPDATE runtime_external_payloads SET expires_at='2000-01-01 00:00:00' WHERE namespace='default'")
            .execute(&store.pool)
            .await
            .unwrap();
        assert_eq!(
            reason(
                store
                    .external_payload_for_fetch(&reference)
                    .await
                    .err()
                    .unwrap()
            ),
            "external_payload_expired"
        );
        sqlx::query("UPDATE runtime_external_payloads SET retained_at='2026-01-01 00:00:00',expires_at=NULL WHERE namespace='default'").execute(&store.pool).await.unwrap();
        assert_eq!(
            store
                .prepare_external_upload(&metadata, uri, now())
                .await
                .unwrap(),
            reference
        );
        let row = sqlx::query(
            "SELECT upload_status,retained_at,expires_at FROM runtime_external_payloads WHERE namespace='default'",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(row.get::<String, _>("upload_status"), "ready");
        assert_eq!(row.get::<String, _>("retained_at"), "2026-01-01 00:00:00");
        assert!(row.get::<Option<String>, _>("expires_at").is_none());
        assert_eq!(
            store
                .external_payload_for_fetch(&reference)
                .await
                .unwrap()
                .reference,
            reference
        );
        store.close().await;
    }

    fn object_path(root: &std::path::Path, reference: &Reference) -> std::path::PathBuf {
        root.join("avro")
            .join(&reference.sha256[..2])
            .join(&reference.sha256)
    }

    async fn setup_store_with_root(
        temp: &tempfile::TempDir,
        namespaces: &[&str],
    ) -> (Store<Sqlite>, LocalStorage, std::path::PathBuf) {
        let store = Store::<Sqlite>::new(
            super::super::sqlite::open(temp.path().join("db.sqlite").to_str().unwrap())
                .await
                .unwrap(),
        );
        store.initialize_namespace_registry().await.unwrap();
        let root = temp.path().join("objects");
        let local = LocalStorage::open(root.clone()).await.unwrap();
        let policy = serde_json::json!({
            "driver": "local",
            "enabled": true,
            "config": { "uri": format!("file://{}", local.canonical_root().display()) }
        });
        for namespace in namespaces {
            if *namespace != "default" {
                sqlx::query(
                    "INSERT INTO workflow_namespaces(name,created_at,updated_at) VALUES ($1,'2026-01-01 00:00:00','2026-01-01 00:00:00')",
                )
                .bind(*namespace)
                .execute(&store.pool)
                .await
                .unwrap();
            }
            store.set_external_policy(namespace, policy.clone()).await.unwrap();
        }
        (store, local, root)
    }

    #[tokio::test]
    async fn slow_payload_put_does_not_block_concurrent_store_writes() {
        let temp = tempfile::tempdir().unwrap();
        let (store, local, _root) = setup_store_with_root(&temp, &["default"]).await;
        let bytes = b"payload written on a slow volume";
        let metadata = expected(bytes);
        let path = object_path(local.canonical_root(), &metadata);
        let (entered, release) = crate::external_payload::local::arm_test_io_pause("put", path.clone());
        let snapshot = capture(
            Cursor::new(bytes.to_vec()),
            metadata.clone(),
            1024,
            temp.path().into(),
            Arc::new(Semaphore::new(1)),
        )
        .await
        .unwrap();
        let upload_store = store.in_namespace("default");
        let upload_local = local.clone();
        let upload = tokio::spawn(async move {
            upload_store
                .upload_external_local(
                    upload_local,
                    metadata,
                    snapshot,
                    now() + chrono::Duration::seconds(60),
                    Quota::default(),
                )
                .await
        });
        tokio::task::spawn_blocking(move || {
            entered
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("upload reached local.put");
        })
        .await
        .unwrap();
        // While local.put() is paused, an unrelated write transaction must not wait.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut tx = store.begin().await.unwrap();
            sqlx::query("UPDATE workflow_namespaces SET updated_at='2026-01-02 00:00:00' WHERE name='default'")
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        })
        .await
        .expect("unrelated write completed while payload put was paused");
        assert!(!upload.is_finished(), "upload is still paused in local.put");
        release.send(()).unwrap();
        let reference = upload.await.unwrap().unwrap();
        let status: String = sqlx::query_scalar("SELECT upload_status FROM runtime_external_payloads WHERE id=$1")
            .bind(&reference.reference_id)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(status, "ready");
        assert!(path.exists());
        store.close().await;
    }

    #[tokio::test]
    async fn slow_payload_delete_does_not_block_writes_and_fences_same_bytes_upload() {
        let temp = tempfile::tempdir().unwrap();
        let (store, local, _root) = setup_store_with_root(&temp, &["default", "other"]).await;
        let bytes = b"payload deleted on a slow volume";
        let metadata = expected(bytes);
        let path = object_path(local.canonical_root(), &metadata);
        let snapshot = capture(
            Cursor::new(bytes.to_vec()),
            metadata.clone(),
            1024,
            temp.path().into(),
            Arc::new(Semaphore::new(1)),
        )
        .await
        .unwrap();
        let reference = store
            .upload_external_local(
                local.clone(),
                metadata.clone(),
                snapshot,
                now() - chrono::Duration::seconds(60),
                Quota::default(),
            )
            .await
            .unwrap();
        assert!(path.exists());

        // 1. Expired-upload cleanup pauses in local.delete().
        let (entered, release) =
            crate::external_payload::local::arm_test_io_pause("delete", path.clone());
        let cleanup_store = store.in_namespace("default");
        let cleanup = tokio::spawn(async move { cleanup_store.payload_cleanup_pass(10, 60).await });
        tokio::task::spawn_blocking(move || {
            entered
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("cleanup reached local.delete");
        })
        .await
        .unwrap();

        // Unrelated write completes immediately while local.delete() is paused.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut tx = store.begin().await.unwrap();
            sqlx::query("UPDATE workflow_namespaces SET updated_at='2026-01-02 00:00:00' WHERE name='default'")
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        })
        .await
        .expect("unrelated write completed while cleanup delete was paused");

        // Same-namespace AND cross-namespace uploads of the same bytes are fenced.
        for ns in ["default", "other"] {
            let ns_store = store.in_namespace(ns);
            let snap = capture(
                Cursor::new(bytes.to_vec()),
                metadata.clone(),
                1024,
                temp.path().into(),
                Arc::new(Semaphore::new(1)),
            )
            .await
            .unwrap();
            let err = ns_store
                .upload_external_local(
                    local.clone(),
                    metadata.clone(),
                    snap,
                    now() + chrono::Duration::seconds(60),
                    Quota::default(),
                )
                .await
                .unwrap_err();
            assert_eq!(reason(err), "external_payload_unavailable", "namespace {ns}");
        }

        release.send(()).unwrap();
        let report = cleanup.await.unwrap().unwrap();
        assert_eq!(report["deleted_backing_objects"], 1, "{report}");
        assert!(!path.exists());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM runtime_external_payloads WHERE id=$1")
                .bind(&reference.reference_id)
                .fetch_one(&store.pool)
                .await
                .unwrap(),
            0
        );

        // 2. Committed retention deletion pauses in local.delete_uri().
        let snap = capture(
            Cursor::new(bytes.to_vec()),
            metadata.clone(),
            1024,
            temp.path().into(),
            Arc::new(Semaphore::new(1)),
        )
        .await
        .unwrap();
        let reuploaded = store
            .upload_external_local(
                local.clone(),
                metadata.clone(),
                snap,
                now() + chrono::Duration::seconds(60),
                Quota::default(),
            )
            .await
            .unwrap();
        let uri = local.uri_for(&reuploaded).unwrap();
        let deletion_id = {
            let mut tx = store.begin().await.unwrap();
            sqlx::query("DELETE FROM runtime_external_payloads WHERE id=$1")
                .bind(&reuploaded.reference_id)
                .execute(&mut *tx)
                .await
                .unwrap();
            let policy = serde_json::json!({
                "driver": "local",
                "enabled": true,
                "config": { "uri": format!("file://{}", local.canonical_root().display()) }
            });
            let deletion_id = Store::<Sqlite>::stage_payload_deletion(&mut tx, "default", &uri, &policy)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            deletion_id
        };
        let (entered, release) =
            crate::external_payload::local::arm_test_io_pause("delete_uri", path.clone());
        let settle_store = store.in_namespace("default");
        let settle_ids = vec![deletion_id.clone()];
        let settle = tokio::spawn(async move { settle_store.settle_payload_deletions(&settle_ids).await });
        tokio::task::spawn_blocking(move || {
            entered
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("settle reached local.delete_uri");
        })
        .await
        .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut tx = store.begin().await.unwrap();
            sqlx::query("UPDATE workflow_namespaces SET updated_at='2026-01-03 00:00:00' WHERE name='default'")
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        })
        .await
        .expect("unrelated write completed while retention delete was paused");

        let other_snap = capture(
            Cursor::new(bytes.to_vec()),
            metadata.clone(),
            1024,
            temp.path().into(),
            Arc::new(Semaphore::new(1)),
        )
        .await
        .unwrap();
        let err = store
            .in_namespace("other")
            .upload_external_local(
                local.clone(),
                metadata.clone(),
                other_snap,
                now() + chrono::Duration::seconds(60),
                Quota::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(reason(err), "external_payload_unavailable");

        release.send(()).unwrap();
        settle.await.unwrap();
        assert!(!path.exists());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM dw_external_payload_deletions")
                .fetch_one(&store.pool)
                .await
                .unwrap(),
            0
        );
        store.close().await;
    }

    #[tokio::test]
    async fn slow_upload_racing_expired_cleanup_leaves_no_orphan_file() {
        let temp = tempfile::tempdir().unwrap();
        let (store, local, _root) = setup_store_with_root(&temp, &["default"]).await;

        // Ordering A: cleanup removes the expired row completely before slow local.put() finishes.
        let bytes_a = b"slow upload finishes after cleanup removed its row";
        let meta_a = expected(bytes_a);
        let path_a = object_path(local.canonical_root(), &meta_a);
        let (entered, release) =
            crate::external_payload::local::arm_test_io_pause("put", path_a.clone());
        let snap_a = capture(
            Cursor::new(bytes_a.to_vec()),
            meta_a.clone(),
            1024,
            temp.path().into(),
            Arc::new(Semaphore::new(1)),
        )
        .await
        .unwrap();
        let upload_store = store.in_namespace("default");
        let upload_local = local.clone();
        let upload_a = tokio::spawn(async move {
            upload_store
                .upload_external_local(
                    upload_local,
                    meta_a,
                    snap_a,
                    now() - chrono::Duration::seconds(60),
                    Quota::default(),
                )
                .await
        });
        tokio::task::spawn_blocking(move || {
            entered
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("upload A paused in local.put");
        })
        .await
        .unwrap();
        // Cleanup runs and removes the expired writing row while local.put() is still paused.
        let report = store.payload_cleanup_pass(10, 60).await.unwrap();
        assert_eq!(report["deleted_references"], 1, "{report}");
        release.send(()).unwrap();
        let err = upload_a.await.unwrap().unwrap_err();
        assert_eq!(reason(err), "external_payload_storage_binding_unavailable");
        // The file was written after cleanup ran, so Phase 2 must have staged a
        // pending deletion that the next cleanup pass removes cleanly.
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM dw_external_payload_deletions")
                .fetch_one(&store.pool)
                .await
                .unwrap(),
            1
        );
        let report2 = store.payload_cleanup_pass(10, 60).await.unwrap();
        assert_eq!(report2["retention_cleanup"]["pending"], 0, "{report2}");
        assert!(!path_a.exists());

        // Ordering B: cleanup marks row `deleting` and pauses in local.delete(); slow local.put()
        // finishes and runs Phase 2 BEFORE cleanup Phase 2.
        let bytes_b = b"slow upload finishes while cleanup is mid-delete";
        let meta_b = expected(bytes_b);
        let path_b = object_path(local.canonical_root(), &meta_b);
        let (put_entered, put_release) =
            crate::external_payload::local::arm_test_io_pause("put", path_b.clone());
        let (del_entered, del_release) =
            crate::external_payload::local::arm_test_io_pause("delete", path_b.clone());
        let snap_b = capture(
            Cursor::new(bytes_b.to_vec()),
            meta_b.clone(),
            1024,
            temp.path().into(),
            Arc::new(Semaphore::new(1)),
        )
        .await
        .unwrap();
        let upload_store = store.in_namespace("default");
        let upload_local = local.clone();
        let upload_b = tokio::spawn(async move {
            upload_store
                .upload_external_local(
                    upload_local,
                    meta_b,
                    snap_b,
                    now() - chrono::Duration::seconds(60),
                    Quota::default(),
                )
                .await
        });
        tokio::task::spawn_blocking(move || {
            put_entered
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("upload B paused in local.put");
        })
        .await
        .unwrap();
        let cleanup_store = store.in_namespace("default");
        let cleanup_b = tokio::spawn(async move { cleanup_store.payload_cleanup_pass(10, 60).await });
        tokio::task::spawn_blocking(move || {
            del_entered
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("cleanup B paused in local.delete");
        })
        .await
        .unwrap();
        // Let upload B finish writing & run Phase 2 while cleanup B is still paused in delete.
        put_release.send(()).unwrap();
        let err = upload_b.await.unwrap().unwrap_err();
        assert_eq!(reason(err), "external_payload_unavailable");
        // Now let cleanup B finish: its Phase 2 sees the claim was superseded and keeps the row.
        del_release.send(()).unwrap();
        let report_b = cleanup_b.await.unwrap().unwrap();
        assert_eq!(report_b["skipped"], 1, "{report_b}");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM runtime_external_payloads")
                .fetch_one(&store.pool)
                .await
                .unwrap(),
            1
        );
        // Next cleanup pass deletes both the row and any file left on disk.
        let report_b2 = store.payload_cleanup_pass(10, 60).await.unwrap();
        assert_eq!(report_b2["deleted_backing_objects"], 1, "{report_b2}");
        assert!(!path_b.exists());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM runtime_external_payloads")
                .fetch_one(&store.pool)
                .await
                .unwrap(),
            0
        );
        store.close().await;
    }
}
