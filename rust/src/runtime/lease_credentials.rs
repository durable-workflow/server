//! A lease's owner and attempt number are not secret: another worker can
//! read them from history, worker listings and refusal bodies. Settling,
//! renewing or releasing a lease also proves the caller holds the lease
//! owner's current registration token, which only that worker received.
//!
//! Workers opt in by declaring [`LEASE_TOKEN_CAPABILITY`] when they register;
//! after that, their lease requests without the token are refused.
//! `DW_WORKER_LEASE_CREDENTIAL=required` requires the token from every worker.
use std::sync::OnceLock;

use super::transaction::Transaction;
use super::{Result, backend::Backend, refuse, store::Store};
use axum::http::StatusCode;
use serde_json::Value;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

/// The registration capability a worker declares when it sends its
/// registration token with every lease request.
pub(crate) const LEASE_TOKEN_CAPABILITY: &str = "lease_registration_token";

/// The setting that requires the token from every worker.
pub(crate) const LEASE_CREDENTIAL_SETTING: &str = "DW_WORKER_LEASE_CREDENTIAL";

const CURRENT_TOKEN: &str = "SELECT token FROM dw_worker_registration_incarnations WHERE namespace=$1 AND worker_id=$2 AND status='active' ORDER BY created_at DESC LIMIT 1";
const REGISTRATION_CAPABILITIES: &str = "SELECT capabilities FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LeaseCredentialPolicy {
    /// Workers that declared [`LEASE_TOKEN_CAPABILITY`] must send the token.
    Declared,
    /// Every worker must send the token.
    Required,
}

impl LeaseCredentialPolicy {
    pub(crate) fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some(value) if value.eq_ignore_ascii_case("required") => Self::Required,
            _ => Self::Declared,
        }
    }

    pub(crate) fn configured() -> Self {
        static POLICY: OnceLock<LeaseCredentialPolicy> = OnceLock::new();
        *POLICY.get_or_init(|| Self::parse(std::env::var(LEASE_CREDENTIAL_SETTING).ok().as_deref()))
    }
}

/// Constant-time token comparison.
fn same_token(left: &str, right: &str) -> bool {
    left.len() == right.len() && left.bytes().zip(right.bytes()).fold(0, |differs, (a, b)| differs | (a ^ b)) == 0
}

/// The refusal for a missing or wrong lease credential. It names neither the
/// lease owner nor the expected token.
pub(crate) fn lease_credential_refusal() -> super::RuntimeError {
    refuse(StatusCode::CONFLICT, "lease_credential_mismatch")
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
        Ok(Self::query(REGISTRATION_CAPABILITIES)
            .bind(namespace)
            .bind(worker_id)
            .fetch_optional(&mut **tx)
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
            .map(str::trim)
            .filter(|token| !token.is_empty());
        let Some(presented) = presented else {
            return if Self::lease_credential_required(tx, namespace, lease_owner, policy).await? {
                Err(lease_credential_refusal())
            } else {
                Ok(())
            };
        };
        let current = Self::query(CURRENT_TOKEN)
            .bind(namespace)
            .bind(lease_owner)
            .fetch_optional(&mut **tx)
            .await?
            .map(|row| DB::string(&row, "token"))
            .transpose()?;
        if current.is_some_and(|current| same_token(&current, presented)) {
            Ok(())
        } else {
            Err(lease_credential_refusal())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_required_setting_requires_every_worker() {
        assert_eq!(LeaseCredentialPolicy::parse(Some("required")), LeaseCredentialPolicy::Required);
        assert_eq!(LeaseCredentialPolicy::parse(Some(" Required ")), LeaseCredentialPolicy::Required);
        for value in [None, Some(""), Some("declared"), Some("optional")] {
            assert_eq!(LeaseCredentialPolicy::parse(value), LeaseCredentialPolicy::Declared);
        }
    }

    #[test]
    fn token_comparison_needs_an_exact_match() {
        assert!(same_token("0123456789abcdef0123456789abcdef", "0123456789abcdef0123456789abcdef"));
        assert!(!same_token("0123456789abcdef0123456789abcdef", "0123456789abcdef0123456789abcdee"));
        assert!(!same_token("0123456789abcdef", "0123456789abcdef0123456789abcdef"));
    }
}
