-- Optional per-namespace ceilings for new workflow execution and run timeouts (server#1473).
CREATE TABLE dw_namespace_workflow_deadline_limits (
    namespace TEXT NOT NULL PRIMARY KEY,
    execution_limit_seconds INTEGER CHECK (execution_limit_seconds > 0),
    run_limit_seconds INTEGER CHECK (run_limit_seconds > 0)
);

UPDATE dw_server_schema SET version=27 WHERE engine='rust-development';
