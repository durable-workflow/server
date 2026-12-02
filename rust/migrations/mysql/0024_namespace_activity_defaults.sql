-- Per-namespace attempt timeout overrides for new unbounded activities.
CREATE TABLE dw_namespace_activity_defaults (
    namespace VARCHAR(128) NOT NULL PRIMARY KEY,
    start_to_close_timeout_seconds BIGINT NOT NULL CHECK (start_to_close_timeout_seconds > 0)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
