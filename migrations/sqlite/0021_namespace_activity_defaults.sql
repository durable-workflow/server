-- Per-namespace attempt timeout overrides for new unbounded activities.
CREATE TABLE dw_namespace_activity_defaults (
    namespace TEXT NOT NULL PRIMARY KEY,
    start_to_close_timeout_seconds INTEGER NOT NULL CHECK (start_to_close_timeout_seconds > 0)
);
UPDATE dw_server_schema SET version=21 WHERE engine='rust-development';
