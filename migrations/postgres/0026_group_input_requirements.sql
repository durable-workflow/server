CREATE TABLE public.dw_group_input_requirements (
    workflow_run_id VARCHAR(26) NOT NULL PRIMARY KEY REFERENCES public.workflow_runs(id) ON DELETE CASCADE,
    first_history_sequence BIGINT NOT NULL CHECK (first_history_sequence > 0)
);

INSERT INTO public.dw_group_input_requirements(workflow_run_id, first_history_sequence)
SELECT workflow_run_id, MIN(sequence)
FROM public.workflow_history_events
WHERE event_type IN ('ActivityScheduled', 'ChildWorkflowScheduled')
    AND json_typeof(payload->'grouped_workflow_turn_inputs_required') = 'boolean'
    AND payload->>'grouped_workflow_turn_inputs_required' = 'true'
GROUP BY workflow_run_id;

UPDATE public.dw_server_schema SET version=26 WHERE engine='rust-development';
