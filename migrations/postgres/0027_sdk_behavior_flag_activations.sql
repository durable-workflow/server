CREATE TABLE public.dw_sdk_behavior_flag_activations (
    workflow_run_id VARCHAR(26) NOT NULL,
    history_sequence INTEGER NOT NULL CHECK (history_sequence > 0),
    PRIMARY KEY (workflow_run_id, history_sequence),
    FOREIGN KEY (workflow_run_id, history_sequence)
        REFERENCES public.workflow_history_events(workflow_run_id, sequence) ON DELETE CASCADE
);

INSERT INTO public.dw_sdk_behavior_flag_activations(workflow_run_id, history_sequence)
SELECT workflow_run_id, sequence
FROM public.workflow_history_events
WHERE event_type = 'SdkBehaviorFlagsActivated';

UPDATE public.dw_server_schema SET version=27 WHERE engine='rust-development';
