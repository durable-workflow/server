-- Waterline sign-in sessions (server#1691). The row is keyed by the SHA-256
-- of the opaque session id the browser holds; it never stores the Server
-- token, only an HMAC fingerprint of it and, for a runtime credential, the
-- credential's stored token hash. namespace is the one the session
-- signed in to. Times are Unix milliseconds. The hashes are
-- lowercase hex and compare as exact bytes.
CREATE TABLE dw_waterline_sessions (
    id_hash CHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL PRIMARY KEY,
    credential_kind VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL,
    credential_ref CHAR(64) CHARACTER SET ascii COLLATE ascii_bin NULL,
    token_fingerprint CHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL,
    principal TEXT NOT NULL,
    access VARCHAR(16) CHARACTER SET ascii COLLATE ascii_bin NOT NULL,
    namespace VARCHAR(128) NOT NULL,
    created_at BIGINT NOT NULL,
    last_seen_at BIGINT NOT NULL,
    idle_expires_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    KEY dw_waterline_sessions_credential (token_fingerprint, created_at),
    KEY dw_waterline_sessions_expiry (expires_at),
    KEY dw_waterline_sessions_idle_expiry (idle_expires_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
