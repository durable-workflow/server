ALTER TABLE public.workflow_instances ALTER COLUMN execution_timeout_seconds TYPE bigint;
ALTER TABLE public.workflow_runs ALTER COLUMN run_timeout_seconds TYPE bigint;
UPDATE public.dw_server_schema SET version=23 WHERE engine='rust-development' AND version=22;
