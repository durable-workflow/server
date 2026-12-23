//! `DW_WORKER_LEASE_CREDENTIAL`: which workers have to prove that they hold a
//! lease (`lease_credentials.rs`).
use std::sync::OnceLock;

pub(crate) use crate::config_audit::WorkerLeaseCredential as LeaseCredentialPolicy;

static POLICY: OnceLock<LeaseCredentialPolicy> = OnceLock::new();

fn environment(name: &str) -> Option<String> {
    std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
}

/// The process's lease-credential setting. Release builds and integration
/// tests use the `required` default when `DW_WORKER_LEASE_CREDENTIAL` is unset.
/// In-crate unit tests exercise worker flows that predate the registration
/// token, so they select the explicit `declared` compatibility mode instead,
/// as the execution suite does. `tests/lease_credential_default.rs` proves
/// the production default.
fn configured_setting() -> std::result::Result<LeaseCredentialPolicy, &'static str> {
    #[cfg(test)]
    if environment("DW_WORKER_LEASE_CREDENTIAL").is_none() {
        return Ok(LeaseCredentialPolicy::Declared);
    }
    crate::config_audit::worker_lease_credential(environment)
}

impl LeaseCredentialPolicy {
    fn load(policy: Self) -> std::result::Result<Self, &'static str> {
        let configured = *POLICY.get_or_init(|| policy);
        if configured == policy {
            Ok(configured)
        } else {
            Err("DW_WORKER_LEASE_CREDENTIAL cannot change while the process is running.")
        }
    }

    /// Validates `DW_WORKER_LEASE_CREDENTIAL` at startup and fixes the
    /// process's policy. An unrecognized value is a configuration error.
    pub(crate) fn load_configured() -> std::result::Result<Self, &'static str> {
        let policy = configured_setting()?;
        Self::load(policy)
    }

    pub(crate) fn load_explicit(policy: Self) -> std::result::Result<Self, &'static str> {
        Self::load(policy)
    }

    /// The policy fixed at startup. A process that never validated the
    /// setting reads it now, and treats an invalid value as `required`.
    pub(crate) fn configured() -> Self {
        *POLICY.get_or_init(|| {
            configured_setting().unwrap_or(LeaseCredentialPolicy::Required)
        })
    }
}
