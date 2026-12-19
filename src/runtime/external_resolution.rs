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
/// A batch's verified command references, by command index and payload field,
/// and its service-call requests stored by reference, by command index
/// (Server #1746). It reads as the reference map.
#[derive(Default)]
pub(crate) struct PreparedCommands {
    references: BTreeMap<(usize, &'static str), PreparedExternal>,
    pub(super) service_requests: BTreeMap<usize, super::service_calls::requests::ServiceRequest>,
}

impl PreparedCommands {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Whether the batch carries no reference at all.
    pub(super) fn is_empty(&self) -> bool {
        self.references.is_empty() && self.service_requests.is_empty()
    }

    /// The prepared request of the `start_service_operation` command at
    /// `index`.
    pub(super) fn service_request(&self, index: usize) -> Option<&super::service_calls::requests::ServiceRequest> {
        self.service_requests.get(&index)
    }
}

impl std::ops::Deref for PreparedCommands {
    type Target = BTreeMap<(usize, &'static str), PreparedExternal>;

    fn deref(&self) -> &Self::Target {
        &self.references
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

    pub(super) async fn prepare_command_payloads(&self, body: &Value) -> Result<PreparedCommands> {
        let commands = body["commands"]
            .as_array()
            .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_commands"))?;
        if commands.is_empty() && !super::sdk_behavior_flags::has_additions(body)
            && super::condition_resolution_clock::confirmation(Some(body))?.is_none()
        {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_commands"));
        }
        // Local activity payloads admit no protected frame, inline or by
        // reference (Server #1684).
        let selected: Vec<_> = commands
            .iter()
            .enumerate()
            .flat_map(|(index, command)| {
                let fields: &[&'static str] = match command["type"].as_str() {
                    Some("complete_workflow" | "complete_update" | "record_side_effect") => &["result"],
                    Some("schedule_activity" | "start_child_workflow" | "continue_as_new") => &["arguments"],
                    Some(super::local_activities::COMMAND) => &["arguments", "result"],
                    _ => &[],
                };
                let allow_protected = command["type"] != super::local_activities::COMMAND;
                fields.iter().filter_map(move |field| {
                    let value = &command[*field];
                    (value.get("external_payload").is_some() || value.get("external_storage").is_some())
                        .then_some(((index, *field), value, allow_protected))
                })
            })
            .collect();
        if selected.is_empty() {
            return Ok(PreparedCommands::new());
        }
        let prepare = async {
            let permit = Arc::new(
                self.external
                    .workers
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| {
                        refuse(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "external_payload_unavailable",
                        )
                    })?,
            );
            let mut prepared = BTreeMap::new();
            for (slot, value, allow_protected) in selected {
                let payload = self
                    .prepare_external_with_permit(value, Some(permit.clone()), allow_protected)
                    .await?
                    .expect("selected external envelope");
                prepared.insert(slot, payload);
            }
            Ok(PreparedCommands { references: prepared, service_requests: BTreeMap::new() })
        };
        // One original deadline covers capacity admission and every reference.
        tokio::time::timeout(self.external.timeout, prepare)
            .await
            .map_err(|_| {
                refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "external_payload_unavailable",
                )
            })?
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
