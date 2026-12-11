-- Waterline sign-in sessions (server#1691). The row is keyed by the SHA-256
-- of the opaque session id the browser holds; it never stores the Server
-- token, only an HMAC fingerprint of it and, for a runtime credential, the
-- credential's stored token hash. namespace is the one the session
-- signed in to. Times are Unix milliseconds.
CREATE TABLE dw_waterline_sessions (
    id_hash TEXT NOT NULL PRIMARY KEY,
    credential_kind TEXT NOT NULL,
    credential_ref TEXT,
    token_fingerprint TEXT NOT NULL,
    principal TEXT NOT NULL,
    access TEXT NOT NULL,
    namespace TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL,
    idle_expires_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX dw_waterline_sessions_credential ON dw_waterline_sessions (token_fingerprint, created_at);
CREATE INDEX dw_waterline_sessions_expiry ON dw_waterline_sessions (expires_at);
CREATE INDEX dw_waterline_sessions_idle_expiry ON dw_waterline_sessions (idle_expires_at);

UPDATE dw_server_schema SET version=28 WHERE engine='rust-development';
