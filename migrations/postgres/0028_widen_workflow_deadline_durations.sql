-- Store the start API's full timeout range (server#1486).
ALTER TABLE public.workflow_instances ALTER COLUMN execution_timeout_seconds TYPE bigint;
ALTER TABLE public.workflow_runs ALTER COLUMN run_timeout_seconds TYPE bigint;

UPDATE public.dw_server_schema SET version=28 WHERE engine='rust-development';
