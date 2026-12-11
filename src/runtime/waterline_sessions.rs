//! Waterline sign-in sessions (server#1691), kept in the shared database
//! so every node of a cluster serves the same session.
//!
//! A row is keyed by the SHA-256 of the opaque session id; the id itself
//! lives only in the browser's `HttpOnly` cookie. The row never holds the
//! Server token: it holds an HMAC fingerprint of it, so a changed role token
//! ends its sessions, and for a runtime credential the credential's stored
//! token hash, so a rotated, revoked or expired credential ends them too.
//! Times are Unix milliseconds, compared the same way on every backend.
use serde_json::Value;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

use super::{Result, backend::Backend, store::Store};

/// The most sessions one credential holds at once, counted per token: every
/// holder of a shared role token shares the cap. Signing in past it ends
/// that token's oldest sessions first. Each client address may also sign in
/// only so often (`waterline::SIGN_INS`), so one holder cannot keep evicting
/// the others.
pub(super) const SESSIONS_PER_CREDENTIAL: i64 = 50;

/// A session as stored.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SessionRecord {
    pub(crate) id_hash: String,
    /// `role:<role>`, `legacy`, `runtime` or `anonymous`.
    pub(crate) credential_kind: String,
    /// A runtime credential's stored token hash.
    pub(crate) credential_ref: Option<String>,
    pub(crate) token_fingerprint: String,
    /// The principal when the session began: subject, roles, method and tenant.
    pub(crate) principal: Value,
    /// `write`, or `read` for a session limited to the viewer role.
    pub(crate) access: String,
    /// The namespace the session signed in to, which requests that name
    /// none act in.
    pub(crate) namespace: String,
    pub(crate) created_at: i64,
    pub(crate) last_seen_at: i64,
    pub(crate) idle_expires_at: i64,
    pub(crate) expires_at: i64,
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
    fn waterline_session_record(row: &DB::Row) -> Result<SessionRecord> {
        Ok(SessionRecord {
            id_hash: DB::string(row, "id_hash")?,
            credential_kind: DB::string(row, "credential_kind")?,
            credential_ref: DB::optional_string(row, "credential_ref")?,
            token_fingerprint: DB::string(row, "token_fingerprint")?,
            principal: serde_json::from_str(&DB::string(row, "principal")?)?,
            access: DB::string(row, "access")?,
            namespace: DB::string(row, "namespace")?,
            created_at: DB::number(row, "created_at")?,
            last_seen_at: DB::number(row, "last_seen_at")?,
            idle_expires_at: DB::number(row, "idle_expires_at")?,
            expires_at: DB::number(row, "expires_at")?,
        })
    }

    /// Records a new session, first ending `replaces` (the session the
    /// browser signed in from, so sign-in always rotates the id) and then
    /// any of the credential's sessions past `SESSIONS_PER_CREDENTIAL`.
    pub(crate) async fn create_waterline_session(&self, session: &SessionRecord, replaces: Option<&str>) -> Result<()> {
        let mut tx = self.begin().await?;
        if let Some(previous) = replaces {
            Self::query("DELETE FROM dw_waterline_sessions WHERE id_hash=$1").bind(previous).execute(&mut *tx).await?;
        }
        Self::query("INSERT INTO dw_waterline_sessions(id_hash,credential_kind,credential_ref,token_fingerprint,principal,access,namespace,created_at,last_seen_at,idle_expires_at,expires_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)")
            .bind(session.id_hash.as_str())
            .bind(session.credential_kind.as_str())
            .bind(session.credential_ref.as_deref())
            .bind(session.token_fingerprint.as_str())
            .bind(session.principal.to_string())
            .bind(session.access.as_str())
            .bind(session.namespace.as_str())
            .bind(session.created_at)
            .bind(session.last_seen_at)
            .bind(session.idle_expires_at)
            .bind(session.expires_at)
            .execute(&mut *tx)
            .await?;
        // The newest session past the cap, in (created_at, id_hash) order;
        // it and every one before it end, oldest first.
        let first_ended = Self::query("SELECT created_at,id_hash FROM dw_waterline_sessions WHERE token_fingerprint=$1 ORDER BY created_at DESC,id_hash DESC LIMIT 1 OFFSET $2")
            .bind(session.token_fingerprint.as_str())
            .bind(SESSIONS_PER_CREDENTIAL)
            .fetch_optional(&mut *tx)
            .await?;
        if let Some(row) = first_ended {
            let (created_at, id_hash) = (DB::number(&row, "created_at")?, DB::string(&row, "id_hash")?);
            Self::query("DELETE FROM dw_waterline_sessions WHERE token_fingerprint=$1 AND (created_at<$2 OR (created_at=$3 AND id_hash<=$4)) AND id_hash<>$5")
                .bind(session.token_fingerprint.as_str())
                .bind(created_at)
                .bind(created_at)
                .bind(id_hash.as_str())
                .bind(session.id_hash.as_str())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The live session with this id hash at `now`, or `None` when it is
    /// unknown, past its lifetime or idle for too long.
    pub(crate) async fn waterline_session(&self, id_hash: &str, now: i64) -> Result<Option<SessionRecord>> {
        let row = Self::query("SELECT id_hash,credential_kind,credential_ref,token_fingerprint,principal,access,namespace,created_at,last_seen_at,idle_expires_at,expires_at FROM dw_waterline_sessions WHERE id_hash=$1 AND expires_at>$2 AND idle_expires_at>$3")
            .bind(id_hash)
            .bind(now)
            .bind(now)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(Self::waterline_session_record).transpose()
    }

    /// Records activity on a session, which moves its idle expiry.
    pub(crate) async fn touch_waterline_session(&self, id_hash: &str, now: i64, idle_expires_at: i64) -> Result<()> {
        Self::query("UPDATE dw_waterline_sessions SET last_seen_at=$1,idle_expires_at=$2 WHERE id_hash=$3")
            .bind(now)
            .bind(idle_expires_at)
            .bind(id_hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Ends a session. Ending one that is already gone is not an error.
    pub(crate) async fn delete_waterline_session(&self, id_hash: &str) -> Result<()> {
        Self::query("DELETE FROM dw_waterline_sessions WHERE id_hash=$1").bind(id_hash).execute(&self.pool).await?;
        Ok(())
    }

    /// Deletes every session that ended by `now`, returning how many. The
    /// per-credential cap keeps the table small, so one statement suffices.
    pub(crate) async fn sweep_waterline_sessions(&self, now: i64) -> Result<u64> {
        let result = Self::query("DELETE FROM dw_waterline_sessions WHERE expires_at<=$1 OR idle_expires_at<=$2")
            .bind(now)
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(DB::affected(result))
    }
}
