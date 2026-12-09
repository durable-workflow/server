CREATE TABLE dw_group_input_requirements (
    workflow_run_id VARCHAR(26) NOT NULL PRIMARY KEY,
    first_history_sequence BIGINT NOT NULL CHECK (first_history_sequence > 0),
    CONSTRAINT dw_group_input_requirements_run FOREIGN KEY (workflow_run_id) REFERENCES workflow_runs(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

INSERT INTO dw_group_input_requirements(workflow_run_id, first_history_sequence)
SELECT e.workflow_run_id, MIN(e.sequence)
FROM workflow_history_events e
WHERE e.event_type IN ('ActivityScheduled', 'ChildWorkflowScheduled')
    AND JSON_TYPE(JSON_EXTRACT(e.payload, '$.grouped_workflow_turn_inputs_required')) = 'BOOLEAN'
    AND JSON_UNQUOTE(JSON_EXTRACT(e.payload, '$.grouped_workflow_turn_inputs_required')) = 'true'
    AND NOT EXISTS (SELECT 1 FROM dw_group_input_requirements r WHERE r.workflow_run_id = e.workflow_run_id)
GROUP BY e.workflow_run_id;
