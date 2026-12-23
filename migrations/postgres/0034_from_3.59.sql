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

ALTER TABLE public.workflow_tasks ADD COLUMN blocked_since timestamp(6) without time zone;

-- A run that no worker could replay is tried again by itself now (#2109). Of
-- the runs that are blocked, one task each becomes an open one: one that runs
-- the workflow, before an update's.
UPDATE public.workflow_tasks SET status='ready',blocked_since=COALESCE(updated_at,leased_at,created_at),
    available_at=now() AT TIME ZONE 'UTC'+interval '1 minute',ready_origin_at=now() AT TIME ZONE 'UTC',
    leased_at=NULL,lease_owner=NULL,lease_expires_at=NULL,repair_available_at=NULL
WHERE id IN (
    SELECT id FROM (
        SELECT t.id AS id,ROW_NUMBER() OVER (PARTITION BY t.workflow_run_id ORDER BY CASE WHEN t.payload->>'workflow_update_id' IS NULL THEN 0 ELSE 1 END,t.available_at,t.created_at,t.id) AS place
        FROM public.workflow_tasks t JOIN public.workflow_runs r ON r.id=t.workflow_run_id
        WHERE t.task_type='workflow' AND t.status='failed' AND t.payload->>'replay_blocked'='true' AND r.status IN ('pending','running','waiting')
            AND NOT EXISTS (SELECT 1 FROM public.workflow_tasks o WHERE o.workflow_run_id=t.workflow_run_id AND o.task_type='workflow' AND o.status IN ('ready','leased') AND o.payload->>'workflow_update_id' IS NULL)
    ) blocked WHERE place=1
);

-- Every change to a summary or a task wrote these, and no query needs them (#2118).
-- Four others serve counts for the metrics here, and stay.
DROP INDEX IF EXISTS public.wfrs_decl_contract_source_idx;
DROP INDEX IF EXISTS public.wfrs_decl_entry_mode_idx;
DROP INDEX IF EXISTS public.wfrs_namespace_sort_idx;
DROP INDEX IF EXISTS public.workflow_run_summaries_archive_command_id_index;
DROP INDEX IF EXISTS public.workflow_run_summaries_archived_at_index;
DROP INDEX IF EXISTS public.workflow_run_summaries_business_key_index;
DROP INDEX IF EXISTS public.workflow_run_summaries_is_current_run_index;
DROP INDEX IF EXISTS public.workflow_run_summaries_namespace_index;
DROP INDEX IF EXISTS public.workflow_run_summaries_repair_attention_index;
DROP INDEX IF EXISTS public.workflow_run_summaries_repair_blocked_reason_index;
DROP INDEX IF EXISTS public.workflow_run_summaries_sort_key_index;
DROP INDEX IF EXISTS public.workflow_run_summaries_sort_order_index;
DROP INDEX IF EXISTS public.workflow_run_summaries_status_bucket_index;
DROP INDEX IF EXISTS public.workflow_run_summaries_status_bucket_started_at_index;
DROP INDEX IF EXISTS public.workflow_tasks_dispatch_order_index;
DROP INDEX IF EXISTS public.workflow_tasks_prom_metrics_queue_idx;
DROP INDEX IF EXISTS public.workflow_tasks_sticky_claimed_at_index;
DROP INDEX IF EXISTS public.workflow_tasks_sticky_replay_mode_index;
DROP INDEX IF EXISTS public.workflow_tasks_sticky_until_index;
DROP INDEX IF EXISTS public.workflow_tasks_sticky_worker_id_index;
DROP INDEX IF EXISTS public.workflow_tasks_workflow_run_id_index;

-- The first maintenance pass writes the summary of every open run (#2069).
INSERT INTO public.dw_run_summary_outbox(run_id) SELECT id FROM public.workflow_runs WHERE closed_at IS NULL;

UPDATE public.dw_server_schema SET version=34 WHERE engine='rust-development';
