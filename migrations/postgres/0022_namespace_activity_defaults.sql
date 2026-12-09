-- Per-namespace attempt timeout overrides for new unbounded activities.
CREATE TABLE public.dw_namespace_activity_defaults (
    namespace text PRIMARY KEY,
    start_to_close_timeout_seconds bigint NOT NULL CONSTRAINT dw_namespace_activity_timeout_positive CHECK (start_to_close_timeout_seconds > 0)
);
UPDATE public.dw_server_schema SET version=22 WHERE engine='rust-development';
