-- From the schema of Server 3.59.0 to 3.75.1.

-- The cache of what a parent's children had done, and the triggers that kept
-- it current, are gone (#2129).
DROP TRIGGER IF EXISTS dw_child_summary_call ON public.workflow_child_calls;
DROP TRIGGER IF EXISTS dw_child_summary_current ON public.workflow_instances;
DROP TRIGGER IF EXISTS dw_child_summary_failure ON public.workflow_failures;
DROP TRIGGER IF EXISTS dw_child_summary_history ON public.workflow_history_events;
DROP TRIGGER IF EXISTS dw_child_summary_link ON public.workflow_links;
DROP TRIGGER IF EXISTS dw_child_summary_run ON public.workflow_runs;
DROP TRIGGER IF EXISTS dw_child_summary_signal ON public.workflow_signal_records;
DROP TRIGGER IF EXISTS dw_child_summary_summary ON public.workflow_run_summaries;
DROP TRIGGER IF EXISTS dw_child_summary_task ON public.workflow_tasks;
DROP TRIGGER IF EXISTS dw_child_summary_wait ON public.workflow_run_waits;
DROP TABLE IF EXISTS public.dw_child_summary_checkpoints;
DROP FUNCTION IF EXISTS public.dw_track_child_summary_change();

-- The first maintenance pass writes the summary of every open run (#2069).
INSERT INTO public.dw_run_summary_outbox(run_id) SELECT id FROM public.workflow_runs WHERE closed_at IS NULL;

UPDATE public.dw_server_schema SET version=34 WHERE engine='rust-development';
