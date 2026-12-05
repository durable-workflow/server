CREATE TABLE dw_workflow_turns (
    workflow_run_id VARCHAR(26) NOT NULL,
    turn_sequence BIGINT NOT NULL CHECK (turn_sequence > 0),
    history_start_sequence BIGINT NOT NULL CHECK (history_start_sequence >= 0),
    history_end_sequence BIGINT,
    writing_task_id VARCHAR(26),
    open_guard SMALLINT,
    staged_patch_states longtext CHARACTER SET utf8mb4 COLLATE utf8mb4_bin,
    PRIMARY KEY (workflow_run_id, turn_sequence),
    UNIQUE KEY dw_workflow_turns_one_open (workflow_run_id, open_guard),
    CONSTRAINT dw_workflow_turns_run FOREIGN KEY (workflow_run_id) REFERENCES workflow_runs(id) ON DELETE CASCADE,
    CONSTRAINT dw_workflow_turns_end CHECK (history_end_sequence >= history_start_sequence),
    CONSTRAINT dw_workflow_turns_states_json CHECK (json_valid(staged_patch_states)),
    CONSTRAINT dw_workflow_turns_writer CHECK (
        (history_end_sequence IS NULL AND writing_task_id IS NOT NULL AND open_guard IS NOT NULL AND open_guard = 1)
        OR (history_end_sequence IS NOT NULL AND writing_task_id IS NULL AND open_guard IS NULL)
    )
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE dw_workflow_turn_inputs (
    workflow_run_id VARCHAR(26) NOT NULL,
    history_sequence INT UNSIGNED NOT NULL,
    turn_sequence BIGINT NOT NULL,
    application_ordinal BIGINT NOT NULL CHECK (application_ordinal > 0),
    PRIMARY KEY (workflow_run_id, history_sequence),
    CONSTRAINT dw_workflow_turn_inputs_apply_order UNIQUE (workflow_run_id, turn_sequence, application_ordinal),
    KEY dw_workflow_turn_inputs_turn (workflow_run_id, turn_sequence, history_sequence),
    CONSTRAINT dw_workflow_turn_inputs_turn_fk FOREIGN KEY (workflow_run_id, turn_sequence) REFERENCES dw_workflow_turns(workflow_run_id, turn_sequence) ON DELETE CASCADE,
    CONSTRAINT dw_workflow_turn_inputs_event FOREIGN KEY (workflow_run_id, history_sequence) REFERENCES workflow_history_events(workflow_run_id, sequence) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE dw_staged_workflow_patches (
    namespace VARCHAR(255) NOT NULL,
    task_queue VARCHAR(255) NOT NULL,
    patches longtext CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL,
    PRIMARY KEY (namespace, task_queue),
    CONSTRAINT dw_staged_workflow_patches_json CHECK (json_valid(patches))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE dw_staged_workflow_patch_markers (
    workflow_run_id VARCHAR(26) NOT NULL,
    history_sequence INT UNSIGNED NOT NULL CHECK (history_sequence > 0),
    change_id TEXT NOT NULL,
    version SMALLINT NOT NULL CHECK (version IN (-1, 1)),
    PRIMARY KEY (workflow_run_id, history_sequence),
    CONSTRAINT dw_staged_patch_markers_run FOREIGN KEY (workflow_run_id) REFERENCES workflow_runs(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE dw_update_validation_replay (
    validation_task_id VARCHAR(26) NOT NULL PRIMARY KEY,
    replay_state longtext CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL,
    CONSTRAINT dw_update_validation_replay_json CHECK (json_valid(replay_state)),
    CONSTRAINT dw_update_validation_replay_task FOREIGN KEY (validation_task_id) REFERENCES workflow_update_validation_tasks(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
