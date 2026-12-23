//! The prepared local-activity worker routes' refusals, with PHP's 409 body
//! (`PreparedLocalActivityController::unavailable` and `refused`).
//!
//! Native serves every prepared route (Server #1827): prepare, recover, the
//! prefix and group checkpoints and each attempt's routes. A request below
//! protocol 1.20 is refused with `request_protocol`; a claim not issued to a
//! worker that registered the route's capability is refused with
//! `worker_claim_capability`.
//!
//! A version header native does not support at all is refused earlier, by the
//! worker protocol gate, with 400 as in PHP. PHP's own server-protocol reason
//! never applies: native serves cooperative cancellation.
//!
//! PHP reports `(string) $request->input('lease_owner', '')` as `worker_id`. An
//! array or object there is an array-to-string conversion, which Laravel turns
//! into a 500. Native reports an empty `worker_id` instead.
use axum::http::StatusCode;
use serde_json::{Value, json};

/// `PreparedLocalActivityPolicy::MINIMUM_PROTOCOL_VERSION`.
const MINIMUM_PROTOCOL_VERSION: &str = "1.20";

/// Which prepared capability the refused route needs.
#[derive(Clone, Copy)]
pub(crate) enum Capability {
    /// Prepare, recover, control, heartbeat, outcome, acknowledge-cancellation
    /// and the local prefix checkpoint.
    Prepared,
    /// The group checkpoint.
    Groups,
    /// Contract 2's backend-owned retry delay
    /// (`PreparedLocalRetryAdmission::CAPABILITY`).
    Retry,
}

/// `PreparedLocalActivityController::unavailable` for a route native serves:
/// only the request's protocol can be missing.
pub(crate) fn protocol_refusal(body: &Value, protocol: Option<&str>) -> Option<(StatusCode, Value)> {
    (!super::worker_admission::at_least(protocol, MINIMUM_PROTOCOL_VERSION))
        .then(|| refused(body, &["request_protocol"], Capability::Prepared))
}

/// `PreparedLocalActivityController::refused`: PHP's 409 naming what is
/// unavailable.
pub(crate) fn refused(body: &Value, unavailable: &[&str], capability: Capability) -> (StatusCode, Value) {
    let (reason, required) = match capability {
        Capability::Prepared => ("prepared_local_activity_not_supported", CAPABILITY),
        Capability::Groups => ("prepared_local_activity_groups_not_supported", "prepared_local_activity_groups"),
        Capability::Retry => ("prepared_local_activity_not_supported", "activity_retry_delay_override_v1"),
    };
    let worker_id = body["lease_owner"].as_str().map(str::trim).unwrap_or_default();
    let response = json!({
        "reason": reason,
        "required_capability": required,
        "minimum_protocol_version": MINIMUM_PROTOCOL_VERSION,
        "worker_id": worker_id,
        "unavailable": unavailable,
        "remediation": "Use a prepared-local backend and a claim issued to a capable protocol 1.20 worker.",
    });
    (StatusCode::CONFLICT, super::cancellation_scopes::enveloped(response))
}

/// `PreparedLocalActivityPolicy::CAPABILITY`.
pub(crate) const CAPABILITY: &str = "prepared_local_activities";
/// Whether `server_capabilities` serves prepared local activities, and with
/// them the local cancellation policies and scoped prepared local members
/// (Server #1827, #1808).
pub(crate) const ADVERTISED: bool = true;
/// The group checkpoint's capability (`PreparedLocalActivityPolicy::GROUPS_CAPABILITY`).
pub(crate) const GROUPS_CAPABILITY: &str = "prepared_local_activity_groups";
/// Whether `server_capabilities` advertises groups of prepared local
/// activities (Server #1827). The route serves only a claim issued to a
/// worker that registered the capability.
pub(crate) const GROUPS_ADVERTISED: bool = true;

/// Whether a prepared claim was also issued to a worker that registered
/// [`GROUPS_CAPABILITY`] (`supportsGroups`).
pub(super) fn claim_groups(payload: &Value) -> bool {
    claim_prepared(payload)
        && payload[super::cooperative::CLAIM_KEY]["capabilities"]
            .as_array()
            .is_some_and(|capabilities| capabilities.iter().any(|capability| capability == GROUPS_CAPABILITY))
}

/// Whether a claim that supports cooperative cancellation was also issued to
/// a worker that registered `prepared_local_activities`
/// (`PreparedLocalActivityPolicy::currentClaim`).
pub(super) fn claim_prepared(payload: &Value) -> bool {
    payload[super::cooperative::CLAIM_KEY]["capabilities"]
        .as_array()
        .is_some_and(|capabilities| capabilities.iter().any(|capability| capability == CAPABILITY))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claim_without_the_capability_is_refused_for_it() {
        let (status, body) = refused(&json!({"lease_owner": " worker-1 "}), &["worker_claim_capability"], Capability::Prepared);
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["reason"], "prepared_local_activity_not_supported");
        assert_eq!(body["required_capability"], "prepared_local_activities");
        assert_eq!(body["worker_id"], "worker-1");
        assert_eq!(body["unavailable"], json!(["worker_claim_capability"]));
    }

    #[test]
    fn a_group_refusal_names_the_group_capability() {
        let (_, body) = refused(&json!({}), &["worker_claim_capability"], Capability::Groups);
        assert_eq!(body["reason"], "prepared_local_activity_groups_not_supported");
        assert_eq!(body["required_capability"], "prepared_local_activity_groups");
        assert_eq!(body["worker_id"], "");
    }

    #[test]
    fn an_older_worker_is_refused_for_its_protocol() {
        let (_, body) = protocol_refusal(&json!({}), Some("1.19")).expect("refused");
        assert_eq!(body["unavailable"], json!(["request_protocol"]));
        assert!(protocol_refusal(&json!({}), Some("1.20")).is_none());
    }
}
