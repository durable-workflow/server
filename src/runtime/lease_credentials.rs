//! A lease's owner and attempt number are not secret: another worker can
//! read them from history, worker listings and refusal bodies. Settling,
//! renewing or releasing a lease also proves the caller holds the lease
//! owner's current registration token, which only that worker received. A
//! started activity attempt also accepts the token that claimed it, which its
//! own process may still hold (`activity_registrations.rs`, Server #2033).
//!
//! Every worker proves the request by default. The explicit
//! `DW_WORKER_LEASE_CREDENTIAL=declared` compatibility opt-down requires the
//! token only after a worker declares [`LEASE_TOKEN_CAPABILITY`].
//!
//! Consistency: registration (which rotates the token and takes back the
//! replaced worker's workflow leases), the fenced deregistration and every lease
//! request run as serialized transitions (`Store::begin`): one in-process
//! transition queue, and a store-wide lock taken by the transaction itself:
//! `BEGIN IMMEDIATE` on SQLite, `pg_advisory_xact_lock` on PostgreSQL and a
//! `FOR UPDATE` read of the schema row on MySQL/MariaDB. The token is read in
//! the same transaction that changes the lease, so a request either commits
//! before a rotation, with the token that was current, or after it, when the
//! old token matches nothing but the activity attempts it claimed.
use std::sync::OnceLock;

use super::transaction::Transaction;
use super::{Result, backend::Backend, refuse, store::Store};
use axum::http::StatusCode;
use serde_json::Value;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

/// The registration capability a worker declares when it sends its
/// registration token with every lease request.
pub(crate) const LEASE_TOKEN_CAPABILITY: &str = "lease_registration_token";

/// The server capability that tells a worker it may declare
/// [`LEASE_TOKEN_CAPABILITY`] and send its registration token with lease
/// requests. A worker sends the token only to a server that advertises it.
pub(crate) fn capability() -> serde_json::Value {
    serde_json::json!({"supported": true, "version": 1, "field": "registration_token",
        "required_for_every_worker": LeaseCredentialPolicy::configured() == LeaseCredentialPolicy::Required})
}

const REGISTRATION_CAPABILITIES: &str = "SELECT capabilities FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2";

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

/// Constant-time token comparison via SHA-256 digests (no length leak).
fn same_token(left: &str, right: &str) -> bool {
    super::constant_time::eq_str(left, right)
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
    /// Refuses unless `body.registration_token` is `lease_owner`'s current
    /// registration token, or the token is not required for this worker.
    /// Runs inside the caller's transaction, after its owner and attempt
    /// checks, so the token and the lease are read together.
    pub(crate) async fn verify_lease_credential(
        tx: &mut Transaction<'_, DB>,
        namespace: &str,
        lease_owner: &str,
        body: &Value,
    ) -> Result<()> {
        Self::verify_lease_credential_with(tx, namespace, lease_owner, body, LeaseCredentialPolicy::configured()).await
    }

    /// Whether `worker_id`'s requests must carry its registration token.
    pub(crate) async fn lease_credential_required(
        tx: &mut Transaction<'_, DB>,
        namespace: &str,
        worker_id: &str,
        policy: LeaseCredentialPolicy,
    ) -> Result<bool> {
        if policy == LeaseCredentialPolicy::Required {
            return Ok(true);
        }
        Ok(Self::registration_columns(tx, namespace, worker_id, REGISTRATION_CAPABILITIES)
            .await?
            .map(|row| DB::optional_document_row(&row, "capabilities"))
            .transpose()?
            .flatten()
            .is_some_and(|flags| flags.as_array().is_some_and(|flags| flags.iter().any(|flag| flag == LEASE_TOKEN_CAPABILITY))))
    }

    pub(crate) async fn verify_lease_credential_with(
        tx: &mut Transaction<'_, DB>,
        namespace: &str,
        lease_owner: &str,
        body: &Value,
        policy: LeaseCredentialPolicy,
    ) -> Result<()> {
        let presented = body
            .get("registration_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty());
        let Some(presented) = presented else {
            return if Self::lease_credential_required(tx, namespace, lease_owner, policy).await? {
                Err(Self::credential_refusal(tx, namespace, lease_owner).await?)
            } else {
                Ok(())
            };
        };
        let current = Self::current_incarnation_token(tx, namespace, lease_owner).await?;
        if current.is_some_and(|current| same_token(&current, presented)) {
            Ok(())
        } else {
            Err(Self::credential_refusal(tx, namespace, lease_owner).await?)
        }
    }

    /// The refusal for a missing or wrong lease credential. It names neither
    /// the lease owner nor the expected token. Without a record of the worker
    /// it is `worker_not_registered` (Server #2144).
    async fn credential_refusal(tx: &mut Transaction<'_, DB>, namespace: &str, worker_id: &str) -> Result<super::RuntimeError> {
        let reason = Self::registration_refusal(&mut **tx, namespace, worker_id, "lease_credential_mismatch").await?;
        Ok(refuse(StatusCode::CONFLICT, reason))
    }
}
