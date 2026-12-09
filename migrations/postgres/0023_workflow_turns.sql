CREATE TABLE public.dw_workflow_turns (
    workflow_run_id VARCHAR(26) NOT NULL REFERENCES public.workflow_runs(id) ON DELETE CASCADE,
    turn_sequence BIGINT NOT NULL CHECK (turn_sequence > 0),
    history_start_sequence BIGINT NOT NULL CHECK (history_start_sequence >= 0),
    history_end_sequence BIGINT CHECK (history_end_sequence >= history_start_sequence),
    writing_task_id VARCHAR(26),
    open_guard SMALLINT,
    staged_patch_states JSON,
    PRIMARY KEY (workflow_run_id, turn_sequence),
    UNIQUE (workflow_run_id, open_guard),
    CHECK (
        (history_end_sequence IS NULL AND writing_task_id IS NOT NULL AND open_guard IS NOT NULL AND open_guard = 1)
        OR (history_end_sequence IS NOT NULL AND writing_task_id IS NULL AND open_guard IS NULL)
    )
);

CREATE TABLE public.dw_workflow_turn_inputs (
    workflow_run_id VARCHAR(26) NOT NULL,
    history_sequence INTEGER NOT NULL,
    turn_sequence BIGINT NOT NULL,
    application_ordinal BIGINT NOT NULL CHECK (application_ordinal > 0),
    PRIMARY KEY (workflow_run_id, history_sequence),
    CONSTRAINT dw_workflow_turn_inputs_apply_order UNIQUE (workflow_run_id, turn_sequence, application_ordinal),
    FOREIGN KEY (workflow_run_id, turn_sequence) REFERENCES public.dw_workflow_turns(workflow_run_id, turn_sequence) ON DELETE CASCADE,
    FOREIGN KEY (workflow_run_id, history_sequence) REFERENCES public.workflow_history_events(workflow_run_id, sequence) ON DELETE CASCADE
);
CREATE INDEX dw_workflow_turn_inputs_turn ON public.dw_workflow_turn_inputs(workflow_run_id, turn_sequence, history_sequence);

CREATE TABLE public.dw_staged_workflow_patches (
    namespace VARCHAR(255) NOT NULL,
    task_queue VARCHAR(255) NOT NULL,
    patches JSON NOT NULL,
    PRIMARY KEY (namespace, task_queue)
);

CREATE TABLE public.dw_staged_workflow_patch_markers (
    workflow_run_id VARCHAR(26) NOT NULL,
    history_sequence INTEGER NOT NULL CHECK (history_sequence > 0),
    change_id TEXT NOT NULL,
    version SMALLINT NOT NULL CHECK (version IN (-1, 1)),
    PRIMARY KEY (workflow_run_id, history_sequence),
    CONSTRAINT dw_staged_patch_markers_run FOREIGN KEY (workflow_run_id) REFERENCES public.workflow_runs(id) ON DELETE CASCADE
);

UPDATE public.dw_server_schema SET version=23 WHERE engine='rust-development';

CREATE TABLE dw_update_validation_replay (
    validation_task_id VARCHAR(26) NOT NULL PRIMARY KEY REFERENCES workflow_update_validation_tasks(id) ON DELETE CASCADE,
    replay_state JSON NOT NULL
);
