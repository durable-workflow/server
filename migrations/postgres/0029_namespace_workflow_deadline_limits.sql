-- Optional per-namespace ceilings for new workflow execution and run timeouts (server#1473).
CREATE TABLE public.dw_namespace_workflow_deadline_limits (
    namespace text PRIMARY KEY,
    execution_limit_seconds bigint CONSTRAINT dw_namespace_workflow_execution_limit_positive CHECK (execution_limit_seconds > 0),
    run_limit_seconds bigint CONSTRAINT dw_namespace_workflow_run_limit_positive CHECK (run_limit_seconds > 0)
);

UPDATE public.dw_server_schema SET version=29 WHERE engine='rust-development';
