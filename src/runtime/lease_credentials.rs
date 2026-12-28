//! A lease's owner and attempt number are not secret: another worker can
//! read them from history, worker listings and refusal bodies. Settling,
//! renewing or releasing a lease also proves the caller holds the lease
//! owner's current registration token, which only that worker received. A
//! started activity attempt also accepts the token that claimed it, which its
//! own process may still hold (`activity_registrations.rs`, Server #2033).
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
use super::transaction::Transaction;
use super::{Result, backend::Backend, refuse, store::Store};
use axum::http::StatusCode;
use serde_json::Value;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

/// The server capability that tells a worker to send its registration token
/// with lease requests.
pub(crate) fn capability() -> serde_json::Value {
    serde_json::json!({"supported": true, "version": 1, "field": "registration_token",
        "required_for_every_worker": true})
}

/// Whether a request without a token is refused. The library's own unit tests
/// call the store without registering a worker; every other test and every
/// release build requires the token.
pub(crate) const TOKEN_REQUIRED: bool = !cfg!(test);

/// Constant-time token comparison via SHA-256 digests (no length leak).
fn same_token(left: &str, right: &str) -> bool {
    super::constant_time::eq_str(left, right)
}

/// Whether `body` carries a non-empty `registration_token`. After
/// `verify_lease_credential` succeeds, this tells the caller that the active
/// registration's token was actually presented (rather than omitted in unit
/// tests where `TOKEN_REQUIRED` is false).
pub(crate) fn has_token(body: &Value) -> bool {
    body.get("registration_token")
        .and_then(Value::as_str)
        .is_some_and(|token| !token.is_empty())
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
    /// registration token.
    /// Runs inside the caller's transaction, after its owner and attempt
    /// checks, so the token and the lease are read together.
    pub(crate) async fn verify_lease_credential(
        tx: &mut Transaction<'_, DB>,
        namespace: &str,
        lease_owner: &str,
        body: &Value,
    ) -> Result<()> {
        let presented = body
            .get("registration_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty());
        let Some(presented) = presented else {
            return if TOKEN_REQUIRED {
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
