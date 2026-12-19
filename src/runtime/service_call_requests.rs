//! Server #1746: a service call's request payload stored by reference
//! (`{codec, external_payload}`), carried into the target namespace.
//!
//! The engine resolves such a request to its bytes and lets the target store
//! them as it stores any input (`ExternalPayloads::externalizeForNamespace`
//! under the target namespace's policy, `DefaultServiceControlPlane::
//! workflowCommandOptions`). Native's external payload registry is per
//! namespace, so a reference is only ever read in the namespace that
//! registered it, and each handler kind takes the request as follows:
//!
//! - **Stored** (`workflow_run`, a running `activity_execution`): the
//!   request becomes the target's durable input, a started run's or a
//!   scheduled activity's arguments. When the target namespace's enabled
//!   storage policy keeps a value of this size by reference (above its
//!   threshold, or above the inline limit), the bytes are copied into the
//!   target namespace's storage, under its binding and quota, with the same
//!   codec, size and SHA-256, and the target holds that copy. Otherwise the
//!   bytes go inline, within `DW_MAX_PAYLOAD_BYTES`.
//! - **Inline** (`workflow_signal`, `workflow_update`, `workflow_query`,
//!   `invocable_http`): the handler reads the request's values, or sends
//!   them to a carrier, so it takes the bytes inline, within
//!   `DW_MAX_PAYLOAD_BYTES`. A carrier is never sent a reference: reading it
//!   would need the Server's payload route and a credential.
//!
//! On the authored path the reference is the caller's. It is read in the
//! caller's namespace before the caller's completion opens its transaction,
//! where nothing is locked, and claimed in that transaction with the
//! caller's history, which records it. A copy is registered in the target
//! namespace before the transaction too (a storage write cannot run inside
//! it) and claimed in the transaction only when the call's target holds it.
//! An unclaimed copy, from a call refused at its boundary or a start that
//! linked an existing run, expires as an abandoned upload.
//!
//! On the client path (`execute`) the request's namespace is the operation's
//! namespace, as in the engine ("caller_namespace is a policy identity, not a
//! storage authority"), so a stored handler holds the reference itself.
//!
//! What a caller's reference cannot be read for, and what a handler cannot
//! take, fails the call with a typed failure. A transient storage outage is a
//! retryable refusal of the completion instead, since nothing is recorded.
use super::*;
use crate::external_payload::Reference;
use crate::runtime::external_resolution::{PreparedExternal, STORED_PREFIX};
use crate::runtime::runtime_credentials::Principal;

/// The caller's reference names nothing readable in the caller's namespace:
/// none there (another namespace's reference reads the same), or expired.
pub(crate) const NOT_FOUND: &str = "external_request_payload_not_found";
/// The reference's codec, size or SHA-256 does not match its registration
/// or its stored bytes.
pub(crate) const INTEGRITY: &str = "external_request_payload_integrity_mismatch";
/// The caller namespace's storage refused the read, or its original
/// binding is unavailable.
pub(crate) const UNREADABLE: &str = "external_request_payload_unreadable";
/// An inline handler's request is above `DW_MAX_PAYLOAD_BYTES`.
pub(crate) const TOO_LARGE: &str = "external_request_payload_too_large";
/// A stored handler's request is above the inline limit and the target
/// namespace has no enabled storage that accepts a copy.
pub(crate) const TARGET_STORAGE: &str = "external_request_payload_target_storage_unavailable";
/// The target namespace's external payload quota refused the copy.
pub(crate) const TARGET_QUOTA: &str = "external_request_payload_target_quota_exceeded";

/// How a handler kind takes its request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Carry {
    /// As the target's durable input: a copy when the target namespace stores
    /// it by reference, else inline.
    Stored,
    /// As bytes the handler reads or sends.
    Inline,
}

/// How the handler of `kind` takes its request; `runs_activity` is whether
/// an activity binding schedules its activity. None for a handler that
/// takes no request (an issued activity, an unknown kind).
pub(crate) fn carry(kind: Option<&str>, runs_activity: bool) -> Option<Carry> {
    match kind {
        Some("workflow_run") => Some(Carry::Stored),
        Some("activity_execution") if runs_activity => Some(Carry::Stored),
        Some("workflow_signal" | "workflow_update" | "workflow_query" | "invocable_carrier_request") => Some(Carry::Inline),
        _ => None,
    }
}

/// The inline limit, `DW_MAX_PAYLOAD_BYTES`.
fn inline_limit() -> i64 {
    i64::try_from(crate::runtime::payload_limits::max_payload_bytes()).unwrap_or(i64::MAX)
}

fn stored(reference: &Reference) -> String {
    format!("{STORED_PREFIX}{}", serde_json::to_string(reference).expect("reference JSON"))
}

fn unavailable() -> RuntimeError {
    crate::runtime::refuse(StatusCode::SERVICE_UNAVAILABLE, "external_payload_unavailable")
}

/// The retryable refusal of a completion whose prepared request no longer
/// fits its transaction (the operation changed, or a reused call is gone):
/// nothing is written, and the retried completion prepares it again.
pub(crate) fn retry() -> RuntimeError {
    unavailable()
}

/// A transaction step on a reference that the preparation found: losing it
/// since is a race, which the retried completion prepares again.
pub(crate) fn retry_on_refusal(error: RuntimeError) -> RuntimeError {
    match error {
        RuntimeError::Refused { .. } | RuntimeError::Protocol { .. } => unavailable(),
        other => other,
    }
}

/// The typed reason a refusal carries, either shape.
fn reason_of(error: &RuntimeError) -> Option<String> {
    match error {
        RuntimeError::Refused { reason, .. } => Some((*reason).to_owned()),
        RuntimeError::Protocol { response, .. } => response["reason"].as_str().map(str::to_owned),
        _ => None,
    }
}

/// The call failure for a caller reference the caller's namespace cannot
/// read, or the refusal itself when it is the command's own (a malformed
/// envelope, an invalid datum) or transient.
fn reference_failure(error: RuntimeError, namespace: &str) -> Result<ServiceRequest> {
    let reason = reason_of(&error).unwrap_or_default();
    let (reason, message) = match reason.as_str() {
        "external_payload_not_found" | "external_payload_expired" => (NOT_FOUND, format!(
            "The request payload reference was not found in the caller's namespace [{namespace}], or it has expired. A service call reads its request only from its caller's namespace.")),
        "external_payload_integrity_mismatch" | "external_payload_oversized" => (INTEGRITY,
            "The request payload reference does not match its registered or stored bytes (codec, size or SHA-256).".to_owned()),
        "external_payload_storage_access_denied" | "external_payload_storage_binding_unavailable" => (UNREADABLE, format!(
            "The caller namespace's external payload storage cannot be read ({reason}).")),
        _ => return Err(error),
    };
    Ok(ServiceRequest::Failed { reason, message })
}

/// The call failure for a copy the target namespace refused, or the refusal
/// itself when it is transient.
fn copy_failure(error: RuntimeError, namespace: &str) -> Result<(&'static str, String)> {
    let reason = reason_of(&error).unwrap_or_default();
    match reason.as_str() {
        "external_payload_namespace_bytes_exhausted" | "external_payload_namespace_objects_exhausted" => Ok((TARGET_QUOTA, format!(
            "The target namespace [{namespace}] external payload quota refused a copy of the request payload ({reason})."))),
        "external_payload_storage_access_denied" | "external_payload_storage_binding_unavailable" | "external_payload_oversized"
        | "external_payload_integrity_mismatch" => Ok((TARGET_STORAGE, format!(
            "The target namespace [{namespace}] external payload storage refused a copy of the request payload ({reason})."))),
        _ => Err(error),
    }
}

/// A copy of the request registered in the target namespace.
#[derive(Clone, Debug)]
pub(crate) struct TargetCopy {
    pub(crate) namespace: String,
    pub(crate) reference: Reference,
    pub(crate) uri: String,
}

/// A `start_service_operation` request stored by reference, as the caller's
/// completion prepared it before its transaction.
#[derive(Debug)]
pub(crate) enum ServiceRequest {
    /// The command reuses a call (`service_call_id`, or a key that already
    /// names one), which runs nothing, so the request is not read.
    Reused,
    /// The target's service-boundary policy refuses this caller, so the
    /// request is neither read nor copied; the boundary records the refusal.
    Refused,
    /// The caller's namespace could not read the reference.
    Failed { reason: &'static str, message: String },
    Resolved(Resolved),
}

/// A caller reference that was read and verified.
#[derive(Debug)]
pub(crate) struct Resolved {
    /// The caller's reference and its registry URI, claimed in the caller's
    /// namespace with the history that records it.
    pub(crate) reference: Reference,
    pub(crate) uri: String,
    /// How the target operation's handler took its request when this was
    /// prepared. A different answer in the transaction is a race.
    pub(crate) planned: Option<Carry>,
    /// The bytes, when the handler takes them inline and they fit.
    pub(crate) inline: Option<String>,
    pub(crate) copy: Option<TargetCopy>,
    /// Why a stored handler got no copy.
    pub(crate) copy_failure: Option<(&'static str, String)>,
}

/// What a handler is given.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Carried {
    /// The Avro blob, or a stored target copy, as the handler's request.
    Request { blob: String, copy: bool },
    Failed(&'static str, String),
    /// The operation changed since the request was prepared.
    Stale,
}

impl Resolved {
    /// The request the handler that takes it as `carry` is given.
    pub(crate) fn carried(&self, carry: Carry, target_namespace: &str) -> Carried {
        if self.planned != Some(carry) {
            return Carried::Stale;
        }
        let size = self.reference.size_bytes;
        match carry {
            Carry::Stored => match (&self.copy, &self.inline, &self.copy_failure) {
                (Some(copy), _, _) => Carried::Request { blob: stored(&copy.reference), copy: true },
                (None, Some(blob), _) => Carried::Request { blob: blob.clone(), copy: false },
                (None, None, Some((reason, message))) => Carried::Failed(reason, message.clone()),
                (None, None, None) => Carried::Failed(TARGET_STORAGE, format!(
                    "The request payload is {size} bytes, above the inline limit of {} bytes (DW_MAX_PAYLOAD_BYTES), and the target namespace [{target_namespace}] has no enabled external payload storage to hold a copy.",
                    inline_limit())),
            },
            Carry::Inline => match &self.inline {
                Some(blob) => Carried::Request { blob: blob.clone(), copy: false },
                None => Carried::Failed(TOO_LARGE, too_large(size)),
            },
        }
    }
}

fn too_large(size: i64) -> String {
    format!("The request payload is {size} bytes. This operation's handler reads its request inline, and the inline limit (DW_MAX_PAYLOAD_BYTES) is {} bytes.",
        inline_limit())
}

/// A client `execute` request's `arguments` stored by reference in the
/// request's namespace, which is the operation's.
#[derive(Clone, Debug)]
pub(crate) struct ClientRequest {
    pub(crate) reference: Reference,
    pub(crate) uri: String,
    pub(crate) inline: Option<String>,
}

impl ClientRequest {
    /// The request the handler that takes it as `carry` is given: a stored
    /// handler holds the reference itself.
    pub(crate) fn carried(&self, carry: Carry) -> Carried {
        match (carry, &self.inline) {
            (Carry::Stored, _) => Carried::Request { blob: stored(&self.reference), copy: true },
            (Carry::Inline, Some(blob)) => Carried::Request { blob: blob.clone(), copy: false },
            (Carry::Inline, None) => Carried::Failed(TOO_LARGE, too_large(self.reference.size_bytes)),
        }
    }
}

/// Whether a call's target holds its stored request: a run it started new,
/// or the activity it scheduled.
pub(crate) fn holds_request(call: &Call) -> bool {
    match call.binding_kind.as_deref() {
        Some("workflow_run") => call.status != "failed" && at(at(&call.metadata, "control_plane"), "outcome") == "started_new",
        Some("activity_execution") => call.status != "failed" && !at(&call.metadata, activities::HOST_RUN).is_null(),
        _ => false,
    }
}

/// What the target operation takes, read before the transaction.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    Reused,
    Refused,
    Handler(Option<Carry>),
}

store_methods! {
    /// Whether the command reuses a call or is refused by the target's
    /// service-boundary policy, and how the target operation's handler takes
    /// its request, read without locking anything.
    pub(crate) async fn service_request_plan(&self, caller: &Principal, caller_namespace: &str, target_namespace: &str,
        names: [&str; 3], key: Option<&str>, mode_override: Option<&str>) -> Result<Plan>
    {
        let target = self.in_namespace(target_namespace);
        let mut tx = self.begin_read().await?;
        let (endpoint, service, operation) = match target.required_operation(&mut tx, names).await {
            Ok(found) => found,
            Err(RuntimeError::Protocol { status, .. }) if status == StatusCode::NOT_FOUND => return Ok(Plan::Handler(None)),
            Err(error) => return Err(error),
        };
        if let Some(key) = key {
            let namespace = operation.row.namespace.clone().unwrap_or_else(|| target_namespace.to_owned());
            if Self::keyed_service_call(&mut tx, &namespace, [&endpoint.row.name, &service.row.name, &operation.row.name], key)
                .await?.is_some()
            {
                return Ok(Plan::Reused);
            }
        }
        // `authorizeServiceOperationCommands`: a caller the target's policy
        // refuses spends none of the target's storage.
        let caller = Caller::from_principal(caller);
        let mode = match mode_override.unwrap_or(operation.mode()).trim().to_ascii_lowercase().as_str() {
            "sync" => "sync",
            _ => "async",
        };
        let request = BoundaryRequest { caller: &caller, caller_namespace: caller_namespace.to_owned(),
            target_namespace: operation.row.namespace.clone().unwrap_or_else(|| target_namespace.to_owned()),
            endpoint: &endpoint, service: &service, operation: &operation, mode };
        if !request.base_decision().allowed() {
            return Ok(Plan::Refused);
        }
        let kind = binding_kind(operation.kind());
        Ok(Plan::Handler(carry(kind, activities::runs(kind, &operation))))
    }
}

fn trimmed(command: &Value, name: &str) -> Option<String> {
    command[name].as_str().map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned)
}

impl crate::runtime::Runtime {
    /// The batch's `start_service_operation` requests stored by reference,
    /// by command index, read in the caller's namespace (this runtime's)
    /// and, where the target keeps a copy, copied into the target namespace.
    /// A command the transaction refuses anyway (no worker, a target the
    /// worker may not reach, a mismatched caller namespace) is left to it.
    pub(crate) async fn prepare_service_requests(&self, body: &Value, worker: Option<&Principal>)
        -> Result<std::collections::BTreeMap<usize, ServiceRequest>>
    {
        let mut prepared = std::collections::BTreeMap::new();
        let Some(commands) = body["commands"].as_array() else {
            return Ok(prepared);
        };
        for (index, command) in commands.iter().enumerate() {
            if command["type"] != authored::COMMAND || command["request_payload"].get("external_payload").is_none() {
                continue;
            }
            // One deadline covers the read and any copy, as for uploads.
            let request = tokio::time::timeout(self.external.timeout, self.prepare_service_request(command, worker))
                .await.map_err(|_| unavailable())??;
            if let Some(request) = request {
                prepared.insert(index, request);
            }
        }
        Ok(prepared)
    }

    async fn prepare_service_request(&self, command: &Value, worker: Option<&Principal>) -> Result<Option<ServiceRequest>> {
        let caller_namespace = self.namespace().to_lowercase();
        let Some(principal) = worker else {
            return Ok(None);
        };
        if trimmed(command, "caller_namespace").is_some_and(|namespace| namespace.to_lowercase() != caller_namespace) {
            return Ok(None);
        }
        let target_namespace = trimmed(command, "namespace").map_or_else(|| caller_namespace.clone(), |namespace| namespace.to_lowercase());
        if principal.visible_tenant().is_some_and(|tenant| tenant != target_namespace) {
            return Ok(None);
        }
        let names = ["endpoint_name", "service_name", "operation_name"].map(|name| trimmed(command, name));
        let [Some(endpoint), Some(service), Some(operation)] = names else {
            return Ok(None);
        };
        let envelope = &command["request_payload"];
        // The envelope's shape first, as on every command payload: exactly
        // codec and a valid reference, before anything is read.
        if envelope.as_object().is_none_or(|map| map.len() != 2 || !map.contains_key("codec")) {
            return Err(crate::runtime::external_transport::typed_error(StatusCode::UNPROCESSABLE_ENTITY, "external_payload_unsupported",
                "External payload envelopes must contain exactly codec and external_payload."));
        }
        Reference::validate(&envelope["external_payload"]).map_err(|error| {
            crate::runtime::external_transport::typed_error(StatusCode::UNPROCESSABLE_ENTITY, "external_payload_unsupported", error.to_string())
        })?;
        let key = if trimmed(command, "service_call_id").is_some() {
            return Ok(Some(ServiceRequest::Reused));
        } else {
            trimmed(command, "idempotency_key")
        };
        let mode_override = trimmed(command, "mode_override");
        let planned = match self.service_request_plan(principal, &caller_namespace, &target_namespace,
            [&endpoint, &service, &operation], key.as_deref(), mode_override.as_deref()).await?
        {
            Plan::Reused => return Ok(Some(ServiceRequest::Reused)),
            Plan::Refused => return Ok(Some(ServiceRequest::Refused)),
            Plan::Handler(carry) => carry,
        };
        // Read and verified in the caller's namespace only: another
        // namespace's reference is not found here.
        let mut prepared = match self.prepare_external(envelope).await {
            Ok(Some(prepared)) => prepared,
            Ok(None) => return Ok(None),
            Err(error) => return reference_failure(error, &caller_namespace).map(Some),
        };
        let size = prepared.reference.size_bytes;
        let fits = size <= inline_limit();
        let mut resolved = Resolved { reference: prepared.reference.clone(), uri: prepared.uri.clone(), planned, inline: None,
            copy: None, copy_failure: None };
        if planned == Some(Carry::Stored)
            && let Some((local, threshold)) = self.target_storage(&target_namespace).await?
            && (size > threshold || !fits)
        {
            match self.copy_into(&target_namespace, local, &mut prepared).await {
                Ok(copy) => resolved.copy = Some(copy),
                Err(error) => resolved.copy_failure = Some(copy_failure(error, &target_namespace)?),
            }
        } else if planned.is_some() && fits {
            resolved.inline = Some(prepared.blob()?);
        }
        prepared.release_snapshot();
        Ok(Some(ServiceRequest::Resolved(resolved)))
    }

    /// The target namespace's enabled local storage and its threshold, or
    /// none.
    async fn target_storage(&self, namespace: &str) -> Result<Option<(crate::external_payload::LocalStorage, i64)>> {
        let metadata = match self.describe_namespace(namespace).await {
            Ok(metadata) => metadata,
            Err(RuntimeError::Protocol { status, .. }) if status == StatusCode::NOT_FOUND => return Ok(None),
            Err(error) => return Err(error),
        };
        let policy = &metadata["external_payload_storage"];
        Ok(crate::runtime::external_transport::local_for(policy, namespace).await?
            .map(|local| (local, crate::runtime::payload_discovery::threshold(policy))))
    }

    /// `externalizeForNamespace` in the target namespace: the verified bytes
    /// written to its storage and registered under its binding and quota,
    /// unclaimed until the call's transaction records it. The registry is
    /// content-addressed per namespace, so the same bytes copied again (a
    /// retried completion) find this registration and object.
    async fn copy_into(&self, namespace: &str, local: crate::external_payload::LocalStorage, prepared: &mut PreparedExternal)
        -> Result<TargetCopy>
    {
        let snapshot = prepared.take_snapshot().ok_or_else(unavailable)?;
        let expected = Reference { reference_id: format!("ep_{}", crate::runtime::store::id()), ..prepared.reference.clone() };
        let uri = local.uri_for(&expected).map_err(crate::runtime::external_transport::snapshot_error)?;
        let quota = self.external.quota(namespace)?;
        let expires = chrono::Duration::try_seconds(self.external.abandoned_seconds.max(1))
            .and_then(|duration| crate::runtime::store::now().checked_add_signed(duration))
            .ok_or_else(unavailable)?;
        let reference = self.in_namespace(namespace).upload_external_local(local, expected, snapshot, expires, quota).await?;
        Ok(TargetCopy { namespace: namespace.to_owned(), reference, uri })
    }

    /// A client `execute` request's `arguments` stored by reference: read
    /// and verified in the request's namespace, refused as the transport
    /// refuses any reference it cannot resolve.
    pub(crate) async fn prepare_client_request(&self, envelope: &Value) -> Result<ClientRequest> {
        let mut prepared = self.prepare_external(envelope).await?.ok_or_else(unavailable)?;
        let inline = if prepared.reference.size_bytes <= inline_limit() { Some(prepared.blob()?) } else { None };
        prepared.release_snapshot();
        Ok(ClientRequest { reference: prepared.reference.clone(), uri: prepared.uri.clone(), inline })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external_payload::REFERENCE_SCHEMA;

    fn reference(size: i64) -> Reference {
        Reference { schema: REFERENCE_SCHEMA, reference_id: "ep_01JCALLER0000000000000000".into(), codec: "avro", size_bytes: size,
            sha256: "a".repeat(64) }
    }

    fn resolved(planned: Option<Carry>, inline: Option<&str>, copy: bool, copy_failure: Option<&'static str>) -> Resolved {
        Resolved { reference: reference(40), uri: "file:///caller/object".into(), planned, inline: inline.map(str::to_owned),
            copy: copy.then(|| TargetCopy { namespace: "billing".into(), reference: Reference { reference_id: "ep_01JTARGET".into(), ..reference(40) },
                uri: "file:///billing/object".into() }),
            copy_failure: copy_failure.map(|reason| (reason, "refused".to_owned())) }
    }

    #[test]
    fn each_handler_kind_takes_its_request_as_designed() {
        assert_eq!(carry(Some("workflow_run"), false), Some(Carry::Stored));
        assert_eq!(carry(Some("activity_execution"), true), Some(Carry::Stored));
        assert_eq!(carry(Some("activity_execution"), false), None, "an issued activity takes no request");
        for kind in ["workflow_signal", "workflow_update", "workflow_query", "invocable_carrier_request"] {
            assert_eq!(carry(Some(kind), false), Some(Carry::Inline), "{kind}");
        }
        assert_eq!(carry(None, false), None);
    }

    #[test]
    fn a_stored_handler_takes_the_target_copy_else_the_inline_bytes_else_a_typed_failure() {
        let copied = resolved(Some(Carry::Stored), None, true, None).carried(Carry::Stored, "billing");
        let Carried::Request { blob, copy: true } = copied else { panic!("{copied:?}") };
        assert!(blob.starts_with(STORED_PREFIX) && blob.contains("ep_01JTARGET") && !blob.contains("ep_01JCALLER"), "{blob}");
        assert_eq!(resolved(Some(Carry::Stored), Some("AA=="), false, None).carried(Carry::Stored, "billing"),
            Carried::Request { blob: "AA==".into(), copy: false });
        assert_eq!(resolved(Some(Carry::Stored), None, false, Some(TARGET_QUOTA)).carried(Carry::Stored, "billing"),
            Carried::Failed(TARGET_QUOTA, "refused".into()));
        let Carried::Failed(reason, message) = resolved(Some(Carry::Stored), None, false, None).carried(Carry::Stored, "billing") else {
            panic!("no storage")
        };
        assert_eq!(reason, TARGET_STORAGE);
        assert!(message.contains("[billing]") && message.contains("DW_MAX_PAYLOAD_BYTES"), "{message}");
    }

    #[test]
    fn an_inline_handler_takes_the_bytes_or_fails_too_large() {
        assert_eq!(resolved(Some(Carry::Inline), Some("AA=="), false, None).carried(Carry::Inline, "billing"),
            Carried::Request { blob: "AA==".into(), copy: false });
        let Carried::Failed(reason, message) = resolved(Some(Carry::Inline), None, false, None).carried(Carry::Inline, "billing") else {
            panic!("too large")
        };
        assert_eq!(reason, TOO_LARGE);
        assert!(message.contains("40 bytes"), "{message}");
        // An operation whose handler changed since the request was prepared
        // is a race: the completion is retried and prepared again.
        assert_eq!(resolved(Some(Carry::Inline), Some("AA=="), false, None).carried(Carry::Stored, "billing"), Carried::Stale);
        assert_eq!(resolved(None, None, false, None).carried(Carry::Inline, "billing"), Carried::Stale);
    }

    #[test]
    fn a_client_request_holds_its_own_reference_for_a_stored_handler() {
        let request = ClientRequest { reference: reference(40), uri: "file:///billing/object".into(), inline: Some("AA==".into()) };
        let Carried::Request { blob, copy: true } = request.carried(Carry::Stored) else { panic!("stored") };
        assert!(blob.starts_with(STORED_PREFIX) && blob.contains("ep_01JCALLER"), "{blob}");
        assert_eq!(request.carried(Carry::Inline), Carried::Request { blob: "AA==".into(), copy: false });
        let large = ClientRequest { inline: None, ..request };
        assert!(matches!(large.carried(Carry::Inline), Carried::Failed(TOO_LARGE, _)));
    }

    #[test]
    fn reference_refusals_become_typed_call_failures_unless_they_are_the_commands_own_or_transient() {
        let failed = |reason: &'static str, status| match reference_failure(crate::runtime::refuse(status, reason), "default") {
            Ok(ServiceRequest::Failed { reason, .. }) => Some(reason),
            Ok(other) => panic!("{other:?}"),
            Err(_) => None,
        };
        assert_eq!(failed("external_payload_not_found", StatusCode::NOT_FOUND), Some(NOT_FOUND));
        assert_eq!(failed("external_payload_expired", StatusCode::GONE), Some(NOT_FOUND));
        assert_eq!(failed("external_payload_integrity_mismatch", StatusCode::UNPROCESSABLE_ENTITY), Some(INTEGRITY));
        assert_eq!(failed("external_payload_oversized", StatusCode::PAYLOAD_TOO_LARGE), Some(INTEGRITY));
        assert_eq!(failed("external_payload_storage_access_denied", StatusCode::FAILED_DEPENDENCY), Some(UNREADABLE));
        assert_eq!(failed("external_payload_unavailable", StatusCode::SERVICE_UNAVAILABLE), None);
        assert_eq!(failed("invalid_external_payload_datum", StatusCode::UNPROCESSABLE_ENTITY), None);
        let copy = |reason: &'static str, status| copy_failure(crate::runtime::refuse(status, reason), "billing").ok().map(|failure| failure.0);
        assert_eq!(copy("external_payload_namespace_bytes_exhausted", StatusCode::TOO_MANY_REQUESTS), Some(TARGET_QUOTA));
        assert_eq!(copy("external_payload_namespace_objects_exhausted", StatusCode::TOO_MANY_REQUESTS), Some(TARGET_QUOTA));
        assert_eq!(copy("external_payload_storage_binding_unavailable", StatusCode::CONFLICT), Some(TARGET_STORAGE));
        assert_eq!(copy("external_payload_namespace_quota_unavailable", StatusCode::SERVICE_UNAVAILABLE), None);
        assert!(matches!(retry_on_refusal(crate::runtime::refuse(StatusCode::NOT_FOUND, "external_payload_not_found")),
            RuntimeError::Refused { status: StatusCode::SERVICE_UNAVAILABLE, reason: "external_payload_unavailable" }));
    }

    #[test]
    fn only_a_target_that_started_or_scheduled_holds_the_stored_request() {
        let started = Call { binding_kind: Some("workflow_run".into()), status: "started".into(),
            metadata: json!({"control_plane": {"outcome": "started_new"}}), ..Call::default() };
        assert!(holds_request(&started));
        let linked = Call { metadata: json!({"control_plane": {"outcome": "returned_existing_active"}}), ..started.clone() };
        assert!(!holds_request(&linked));
        let scheduled = Call { binding_kind: Some("activity_execution".into()), status: "accepted".into(),
            metadata: json!({activities::HOST_RUN: "01JHOST"}), ..Call::default() };
        assert!(holds_request(&scheduled));
        assert!(!holds_request(&Call { status: "failed".into(), ..scheduled }));
        assert!(!holds_request(&Call { binding_kind: Some("workflow_signal".into()), ..Call::default() }));
    }
}
