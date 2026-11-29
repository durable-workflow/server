//! Signal arguments a namespace keeps by reference (Server #979).
//!
//! A signal whose arguments are above the namespace's external payload
//! threshold is admitted by reference: native verifies the referenced blob
//! and stores only the reference. Before applying it, Native verifies the
//! registered object outside the transaction. Plain arguments are projected
//! to the signal value and may get their own reference. A protected signal
//! keeps the original argument envelope for the worker to open.
use super::external_resolution::STORED_PREFIX;
use super::store::PreparedControlArguments;
use super::{Result, Runtime, refuse};
use crate::external_payload::{REFERENCE_SCHEMA, Reference};
use axum::http::StatusCode;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// An admitted signal's arguments. Native can normalize plain values, while
/// an authenticated payload belongs to the caller and worker.
pub(super) enum PreparedSignal {
    Plain(PreparedControlArguments),
    Protected { arguments: String, identity: String },
}

impl PreparedSignal {
    pub(super) fn arguments(&self) -> &str {
        match self {
            Self::Plain(prepared) => &prepared.arguments,
            Self::Protected { arguments, .. } => arguments,
        }
    }

    pub(super) fn command(&self) -> &str {
        match self {
            Self::Plain(prepared) => &prepared.command,
            Self::Protected { arguments, .. } => arguments,
        }
    }

    pub(super) fn digest(&self, operation: &str, name: &str, run: Option<&str>) -> String {
        match self {
            Self::Plain(prepared) => super::command_intent::digest(operation, name, &prepared.values, run),
            Self::Protected { identity, .. } => super::command_intent::protected_digest(operation, name, &[identity], run),
        }
    }
}

/// The unchanged target and contract a worker has to validate. A provisional
/// start reserves its run ID for both attempts of the same atomic intake.
#[derive(Debug, PartialEq, Eq)]
pub struct ProtectedSignalValidation {
    pub(super) run_id: String,
    pub(super) workflow_type: String,
    pub(super) task_queue: String,
    pub(super) compatibility: Option<String>,
    pub(super) fingerprint: Option<String>,
    pub(super) contract: Value,
}

pub(super) fn stale_validation() -> super::RuntimeError {
    refuse(StatusCode::CONFLICT, "protected_signal_validation_stale")
}

/// A signal's stored arguments, resolved for the transaction that applies it.
pub(crate) struct ResolvedSignal {
    pub(super) signal_id: String,
    /// The stored reference this stands for; apply uses the resolution only
    /// while the signal still holds exactly this reference.
    pub(super) stored: String,
    pub(super) payload: ResolvedSignalPayload,
}

pub(super) enum ResolvedSignalPayload {
    Plain { arguments: String, value: Option<StoredValue> },
    Protected,
}

/// A signal value the runtime stored by reference: claimed when it is
/// recorded, otherwise left to abandoned-upload cleanup.
pub(crate) struct StoredValue {
    pub(super) stored: String,
    pub(super) reference: Reference,
    pub(super) uri: String,
    pub(super) namespace: String,
}

fn unavailable() -> super::RuntimeError {
    refuse(StatusCode::SERVICE_UNAVAILABLE, "external_payload_unavailable")
}

fn hex(digest: impl AsRef<[u8]>) -> String {
    digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Runtime {
    /// The task's signal, resolved for the transaction that applies it:
    /// arguments stored by reference are read back, and a value above the
    /// namespace's threshold is stored by reference, however its arguments
    /// arrived. Nothing is read or written unless `body` holds the task's
    /// live claim, as the transaction's guard requires; otherwise the
    /// transaction refuses the request exactly as before.
    pub(super) async fn resolve_task_signal(&self, task_id: &str, body: &serde_json::Value) -> Result<Option<ResolvedSignal>> {
        let Some((signal_id, name, stored)) = self.claimed_task_signal(task_id, body.clone()).await? else {
            return Ok(None);
        };
        let by_reference = stored.starts_with(STORED_PREFIX);
        if !by_reference && crate::codec::protected_prefix(stored.as_bytes()) {
            return Ok(None);
        }
        let storage = self.value_storage().await?;
        // An inline signal in a namespace that stores nothing by reference is
        // applied as before, without any work here.
        if !by_reference && storage.is_none() {
            return Ok(None);
        }
        let resolve = async {
            let arguments = if by_reference {
                let Some(arguments) = self.read_stored(&stored).await? else {
                    return Ok(Some(ResolvedSignal { signal_id, stored, payload: ResolvedSignalPayload::Protected }));
                };
                arguments
            } else {
                stored.clone()
            };
            // Applying a signal is transition work: it never waits for read
            // codec capacity.
            let prepared = super::store::prepare_control_arguments(
                self.transition_codec.clone(),
                name,
                arguments.clone(),
                "invalid_signal_arguments",
                false,
            )
            .await?;
            let value = match storage {
                Some((local, threshold)) => self.store_large_value(local, threshold, &prepared.value).await?,
                None => None,
            };
            Ok((by_reference || value.is_some()).then(|| ResolvedSignal {
                signal_id, stored, payload: ResolvedSignalPayload::Plain { arguments, value },
            }))
        };
        // One deadline covers the read and any write, as for uploads.
        tokio::time::timeout(self.external.timeout, resolve).await.map_err(|_| unavailable())?
    }

    /// The namespace's enabled local storage and its threshold, or none.
    async fn value_storage(&self) -> Result<Option<(crate::external_payload::LocalStorage, i64)>> {
        let metadata = self.describe_namespace(self.namespace()).await?;
        let policy = &metadata["external_payload_storage"];
        Ok(super::external_transport::local_for(policy, self.namespace())
            .await?
            .map(|local| (local, super::payload_discovery::threshold(policy))))
    }

    /// Read a verified plain snapshot. A verified protected snapshot is all
    /// the original reference needs to be reused.
    async fn read_stored(&self, stored: &str) -> Result<Option<String>> {
        let envelope = super::external_resolution::stored_envelope(stored)
            .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_signal_arguments"))?;
        let mut payload = self.prepare_protected_boundary_external(&envelope).await?
            .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_signal_arguments"))?;
        if payload.protected {
            Ok(None)
        } else {
            payload.blob().map(Some)
        }
    }

    /// `externalizeForNamespace`: a value above the namespace's threshold is
    /// written to its storage and registered, unclaimed until the applying
    /// transaction records it. A value at or below it stays inline. Local
    /// objects are content-addressed and registered by their storage URI, so
    /// a retried request finds the same registration instead of adding one.
    async fn store_large_value(
        &self,
        local: crate::external_payload::LocalStorage,
        threshold: i64,
        value: &str,
    ) -> Result<Option<StoredValue>> {
        if i64::try_from(value.len()).unwrap_or(i64::MAX) <= threshold {
            return Ok(None);
        }
        let payload = value.as_bytes().to_vec();
        let sha256 = hex(Sha256::digest(&payload));
        let expected = Reference {
            schema: REFERENCE_SCHEMA,
            // The registry keeps an existing registration of the same
            // content-addressed object and assigns its own id otherwise.
            reference_id: format!("ep_{}", super::store::id()),
            codec: "avro",
            size_bytes: i64::try_from(payload.len()).map_err(|_| unavailable())?,
            sha256,
        };
        let uri = local.uri_for(&expected).map_err(super::external_transport::snapshot_error)?;
        let snapshot = crate::external_payload::capture(
            std::io::Cursor::new(payload),
            expected.clone(),
            self.external.max_bytes,
            std::env::temp_dir(),
            self.external.workers.clone(),
        )
        .await
        .map_err(super::external_transport::snapshot_error)?;
        let quota = self.external.quota(self.namespace())?;
        let expires = chrono::Duration::try_seconds(self.external.abandoned_seconds.max(1))
            .and_then(|duration| super::store::now().checked_add_signed(duration))
            .ok_or_else(unavailable)?;
        let reference = self.upload_external_local(local, expected, snapshot, expires, quota).await?;
        let stored = format!("{STORED_PREFIX}{}", serde_json::to_string(&reference)?);
        Ok(Some(StoredValue { stored, reference, uri, namespace: self.namespace().to_owned() }))
    }
}

store_methods! {
    /// The signal a workflow task resumes, while it is still received and
    /// `body` holds the task's live claim (`workflow_task_guard`, read in one
    /// snapshot): its id, name and stored arguments. A request without the
    /// claim gets nothing here and is refused by the transaction as before.
    pub(super) async fn claimed_task_signal(&self, task_id: &str, body: Value) -> Result<Option<(String, String, String)>> {
        let mut tx = self.begin_read().await?;
        let Some(task) = Self::query("SELECT * FROM workflow_tasks WHERE id=$1 AND namespace=$2 AND task_type='workflow'")
            .bind(task_id).bind(self.namespace.as_ref()).fetch_optional(&mut *tx).await?
        else {
            return Ok(None);
        };
        match Self::workflow_task_guard(&mut tx, &task, &body, self.worker_stale_after_seconds).await {
            Ok(()) => {}
            Err(super::RuntimeError::Refused { .. } | super::RuntimeError::Protocol { .. }) => return Ok(None),
            Err(error) => return Err(error),
        }
        let payload = DB::document_row(&task, "payload")?;
        let Some(signal_id) = payload["workflow_signal_id"].as_str().filter(|_| payload["resume_source_kind"] == "workflow_signal") else {
            return Ok(None);
        };
        let Some(signal) = Self::query("SELECT signal_name,arguments FROM workflow_signal_records WHERE id=$1 AND workflow_run_id=$2 AND status='received'")
            .bind(signal_id).bind(DB::string(&task, "workflow_run_id")?).fetch_optional(&mut *tx).await?
        else {
            return Ok(None);
        };
        let Some(arguments) = DB::optional_string(&signal, "arguments")? else {
            return Ok(None);
        };
        Ok(Some((signal_id.to_owned(), DB::string(&signal, "signal_name")?, arguments)))
    }
}
