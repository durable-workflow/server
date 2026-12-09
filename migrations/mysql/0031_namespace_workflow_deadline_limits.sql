-- Optional per-namespace ceilings for new workflow execution and run timeouts (server#1473).
CREATE TABLE dw_namespace_workflow_deadline_limits (
    namespace VARCHAR(128) NOT NULL PRIMARY KEY,
    execution_limit_seconds BIGINT,
    run_limit_seconds BIGINT,
    CONSTRAINT dw_namespace_workflow_execution_limit_positive CHECK (execution_limit_seconds > 0),
    CONSTRAINT dw_namespace_workflow_run_limit_positive CHECK (run_limit_seconds > 0)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
