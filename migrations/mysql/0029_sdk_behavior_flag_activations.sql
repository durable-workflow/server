CREATE TABLE dw_sdk_behavior_flag_activations (
    workflow_run_id VARCHAR(26) NOT NULL,
    history_sequence INT UNSIGNED NOT NULL CHECK (history_sequence > 0),
    PRIMARY KEY (workflow_run_id, history_sequence),
    CONSTRAINT dw_sdk_behavior_flag_activation_event
        FOREIGN KEY (workflow_run_id, history_sequence)
        REFERENCES workflow_history_events(workflow_run_id, sequence) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

INSERT INTO dw_sdk_behavior_flag_activations(workflow_run_id, history_sequence)
SELECT e.workflow_run_id, e.sequence
FROM workflow_history_events e
WHERE BINARY e.event_type = 'SdkBehaviorFlagsActivated'
    AND NOT EXISTS (
        SELECT 1 FROM dw_sdk_behavior_flag_activations a
        WHERE a.workflow_run_id = e.workflow_run_id AND a.history_sequence = e.sequence
    );
