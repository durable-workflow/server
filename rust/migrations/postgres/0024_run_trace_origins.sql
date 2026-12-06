CREATE TABLE public.dw_run_trace_origins (
    workflow_run_id VARCHAR(26) NOT NULL PRIMARY KEY REFERENCES public.workflow_runs(id) ON DELETE CASCADE,
    trace_parent VARCHAR(55) NOT NULL
);
