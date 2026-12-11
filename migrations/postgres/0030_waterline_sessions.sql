-- Waterline sign-in sessions (server#1691). The row is keyed by the SHA-256
-- of the opaque session id the browser holds; it never stores the Server
-- token, only an HMAC fingerprint of it and, for a runtime credential, the
-- credential's stored token hash. namespace is the one the session
-- signed in to. Times are Unix milliseconds.
CREATE TABLE public.dw_waterline_sessions (
    id_hash text PRIMARY KEY,
    credential_kind text NOT NULL,
    credential_ref text,
    token_fingerprint text NOT NULL,
    principal text NOT NULL,
    access text NOT NULL,
    namespace text NOT NULL,
    created_at bigint NOT NULL,
    last_seen_at bigint NOT NULL,
    idle_expires_at bigint NOT NULL,
    expires_at bigint NOT NULL
);
CREATE INDEX dw_waterline_sessions_credential ON public.dw_waterline_sessions USING btree (token_fingerprint, created_at);
CREATE INDEX dw_waterline_sessions_expiry ON public.dw_waterline_sessions USING btree (expires_at);
CREATE INDEX dw_waterline_sessions_idle_expiry ON public.dw_waterline_sessions USING btree (idle_expires_at);

UPDATE public.dw_server_schema SET version=30 WHERE engine='rust-development';
