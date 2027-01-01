-- From the schema of Server 3.85.0.

-- What the workflow knew when its last task left the run waiting.
ALTER TABLE public.workflow_runs ADD COLUMN seen_through integer DEFAULT 0 NOT NULL;

UPDATE public.dw_server_schema SET version=38 WHERE engine='rust-development';
