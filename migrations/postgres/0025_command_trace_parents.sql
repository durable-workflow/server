CREATE TABLE public.dw_command_trace_parents (
    command_id VARCHAR(26) NOT NULL PRIMARY KEY REFERENCES public.workflow_commands(id) ON DELETE CASCADE,
    trace_parent VARCHAR(55) NOT NULL,
    grant_task_id VARCHAR(26),
    grant_attempt BIGINT,
    grant_incarnation_digest VARCHAR(64)
);

UPDATE public.dw_server_schema SET version=25 WHERE engine='rust-development';
