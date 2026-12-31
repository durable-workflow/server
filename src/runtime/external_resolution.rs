//! Verified state-bearing references remain opaque in durable native state.
use super::{Result, Runtime, refuse};
use crate::external_payload::{Reference, Snapshot};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::OwnedSemaphorePermit;

pub(super) const STORED_PREFIX: &str = "dw-native-external-payload-v1:";

pub(crate) struct PreparedExternal {
    pub(super) reference: Reference,
    pub(super) uri: String,
    pub(super) protected: bool,
    // Keep verified bytes and bounded transfer capacity until state commits.
    snapshot: Option<Snapshot>,
}
/// A request's verified references, by their id. The store reads every payload
/// field of a command through it ([`Self::stored`]). By command index: the
/// service-call requests stored by reference (Server #1746) and the decoded
/// arguments of each signal to another workflow.
#[derive(Default)]
pub(crate) struct PreparedCommands {
    references: BTreeMap<String, PreparedExternal>,
    pub(super) service_requests: BTreeMap<usize, super::service_calls::requests::ServiceRequest>,
    pub(super) signals: BTreeMap<usize, super::signal_payloads::PreparedSignal>,
}

impl PreparedCommands {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Whether nothing was prepared, so that the commands say everything.
    pub(super) fn is_empty(&self) -> bool {
        self.references.is_empty() && self.service_requests.is_empty() && self.signals.is_empty()
    }

    /// The verified reference in a payload field, if it holds one.
    pub(super) fn get(&self, envelope: &Value) -> Option<&PreparedExternal> {
        self.references.get(envelope["external_payload"]["reference_id"].as_str()?)
    }

    pub(super) fn get_mut(&mut self, envelope: &Value) -> Option<&mut PreparedExternal> {
        self.references.get_mut(envelope["external_payload"]["reference_id"].as_str()?)
    }

    /// A command's payload as the store keeps it: its verified reference, or
    /// its inline value. A reference that wasn't verified is refused.
    pub(super) fn stored(&self, command: &Value, field: &str) -> Result<String> {
        match self.get(&command[field]) {
            Some(prepared) => Ok(prepared.stored()),
            None => super::envelope(command, field),
        }
    }

    /// The prepared request of the `start_service_operation` command at
    /// `index`.
    pub(super) fn service_request(&self, index: usize) -> Option<&super::service_calls::requests::ServiceRequest> {
        self.service_requests.get(&index)
    }
}

impl PreparedExternal {
    /// The verified payload: the Avro blob the reference stands for, read
    /// once to validate it before the reference alone is stored.
    pub(super) fn blob(&mut self) -> Result<String> {
        use std::io::Read;
        let mut blob = String::new();
        let snapshot = self.snapshot.as_mut()
            .ok_or_else(|| refuse(StatusCode::SERVICE_UNAVAILABLE, "external_payload_unavailable"))?;
        snapshot.read_to_string(&mut blob)
            .map_err(|_| refuse(StatusCode::UNPROCESSABLE_ENTITY, "external_payload_unsupported"))?;
        snapshot.rewind().map_err(super::external_transport::snapshot_error)?;
        Ok(blob.trim().to_owned())
    }

    /// After decoding or hashing the payload, the transaction only needs its
    /// reference and registry URI. Release the transfer slot before another
    /// half of the request, or the worker validator, needs to fetch bytes.
    pub(super) fn release_snapshot(&mut self) {
        self.snapshot = None;
    }

    /// The verified bytes, to write elsewhere: a service call's request
    /// copied into its target namespace (Server #1746).
    pub(super) fn take_snapshot(&mut self) -> Option<Snapshot> {
        self.snapshot.take()
    }

    pub(super) fn stored(&self) -> String {
        format!(
            "{STORED_PREFIX}{}",
            serde_json::to_string(&self.reference).expect("reference JSON")
        )
    }
}

/// `WorkflowController::oversizedPayloadPreview` over a stored command
/// payload: an external reference, native's or one PHP stored, whose size is
/// above `max_payload_bytes`. Only the small reference is read.
pub(super) fn oversized_reference(payload: &str) -> bool {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let size = if let Some(json) = payload.strip_prefix(STORED_PREFIX) {
        serde_json::from_str::<Value>(json).ok().and_then(|reference| reference["size_bytes"].as_u64())
    } else if let Some(encoded) = payload.strip_prefix(super::history_presentation::PHP_EXTERNAL_REFERENCE) {
        STANDARD.decode(encoded).ok()
            .and_then(|json| serde_json::from_slice::<Value>(&json).ok())
            .and_then(|envelope| envelope["external_storage"]["size_bytes"].as_u64())
    } else {
        None
    };
    size.is_some_and(|size| size > super::payload_limits::max_payload_bytes() as u64)
}

pub(super) fn stored_envelope(blob: &str) -> Option<Value> {
    let value = serde_json::from_str(blob.strip_prefix(STORED_PREFIX)?).ok()?;
    let reference = Reference::validate(&value).ok()?;
    Some(json!({"codec":"avro","external_payload":reference}))
}

impl Runtime {
    pub(super) async fn prepare_external(&self, value: &Value) -> Result<Option<PreparedExternal>> {
        self.prepare_external_with_permit(value, None, false).await
    }

    pub(super) async fn prepare_protected_boundary_external(&self, value: &Value) -> Result<Option<PreparedExternal>> {
        self.prepare_external_with_permit(value, None, true).await
    }

    /// Verifies every reference among these payload fields of one request.
    /// The flag allows a protected frame behind it.
    pub(super) async fn verify_references(&self, fields: Vec<(&Value, bool)>) -> Result<PreparedCommands> {
        let selected: Vec<_> = fields.into_iter()
            .filter(|(value, _)| value.get("external_payload").is_some() || value.get("external_storage").is_some())
            .collect();
        let mut prepared = PreparedCommands::new();
        if selected.is_empty() {
            return Ok(prepared);
        }
        let unavailable = || refuse(StatusCode::SERVICE_UNAVAILABLE, "external_payload_unavailable");
        let prepare = async {
            let permit = Arc::new(self.external.workers.clone().acquire_owned().await.map_err(|_| unavailable())?);
            for (value, allow_protected) in selected {
                // The same value again.
                if prepared.get(value).is_some_and(|known| (allow_protected || !known.protected)
                    && *value == json!({"codec": "avro", "external_payload": known.reference}))
                {
                    continue;
                }
                let payload = self
                    .prepare_external_with_permit(value, Some(permit.clone()), allow_protected)
                    .await?
                    .expect("selected external envelope");
                prepared.references.insert(payload.reference.reference_id.clone(), payload);
            }
            Ok(prepared)
        };
        // One original deadline covers capacity admission and every reference.
        tokio::time::timeout(self.external.timeout, prepare).await.map_err(|_| unavailable())?
    }

    async fn prepare_external_with_permit(
        &self,
        value: &Value,
        permit: Option<Arc<OwnedSemaphorePermit>>,
        allow_protected: bool,
    ) -> Result<Option<PreparedExternal>> {
        if value.get("external_storage").is_some() {
            return Err(super::external_transport::provider_reference());
        }
        let Some(reference) = value.get("external_payload") else {
            return Ok(None);
        };
        // `incomingEnvelope`: exactly codec and external_payload; the codec
        // is compared with the registered reference after its lookup.
        if value.as_object().is_none_or(|map| map.len() != 2 || !map.contains_key("codec")) {
            return Err(super::external_transport::typed_error(StatusCode::UNPROCESSABLE_ENTITY, "external_payload_unsupported",
                "External payload envelopes must contain exactly codec and external_payload."));
        }
        // `RuntimeExternalPayloadReference::validate`'s message.
        let reference = Reference::validate(reference).map_err(|error| {
            super::external_transport::typed_error(StatusCode::UNPROCESSABLE_ENTITY, "external_payload_unsupported", error.to_string())
        })?;
        if reference.size_bytes as u64 > self.external.max_bytes.max(1) {
            return Err(refuse(
                StatusCode::PAYLOAD_TOO_LARGE,
                "external_payload_oversized",
            ));
        }
        let prepare = async {
            let registered = self.external_payload_for_fetch(&reference).await?;
            if value["codec"] != reference.codec {
                return Err(refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "external_payload_integrity_mismatch",
                ));
            }
            let storage = self.external_payload_storage(&registered.reference, &registered.uri).await?;
            let snapshot = match permit {
                Some(permit) => {
                    storage
                        .fetch_with_permit(
                            reference.clone(),
                            &registered.uri,
                            self.external.max_bytes,
                            std::env::temp_dir(),
                            permit,
                        )
                        .await
                }
                None => {
                    storage
                        .fetch(
                            reference.clone(),
                            &registered.uri,
                            self.external.max_bytes,
                            std::env::temp_dir(),
                            self.external.workers.clone(),
                        )
                        .await
                }
            }
            .map_err(super::external_transport::snapshot_error)?;
            tokio::task::spawn_blocking(move || {
                let mut snapshot = snapshot;
                let protected = if allow_protected {
                    use std::io::{ErrorKind, Read};
                    let mut prefix = [0; crate::codec::PROTECTED_PREFIX_LEN];
                    let matches = match snapshot.read_exact(&mut prefix) {
                        Ok(()) => crate::codec::protected_prefix(&prefix),
                        Err(error) if error.kind() == ErrorKind::UnexpectedEof => false,
                        Err(_) => return Err(refuse(StatusCode::SERVICE_UNAVAILABLE, "external_payload_unavailable")),
                    };
                    snapshot.rewind().map_err(super::external_transport::snapshot_error)?;
                    matches
                } else {
                    false
                };
                if protected {
                    crate::codec::validate_protected(&mut snapshot)
                } else {
                    crate::codec::ValueCodec::new().and_then(|codec| codec.validate_external(&mut snapshot))
                }
                .map_err(|_| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_external_payload_datum"))?;
                snapshot
                    .rewind()
                    .map_err(super::external_transport::snapshot_error)?;
                Ok(PreparedExternal {
                    reference,
                    uri: registered.uri,
                    protected,
                    snapshot: Some(snapshot),
                })
            })
            .await
            .map_err(|_| {
                refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "external_payload_unavailable",
                )
            })?
        };
        tokio::time::timeout(self.external.timeout, prepare)
            .await
            .map_err(|_| {
                refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "external_payload_unavailable",
                )
            })?
            .map(Some)
    }
}
