CREATE TABLE dw_group_input_requirements (
    workflow_run_id VARCHAR(26) NOT NULL PRIMARY KEY REFERENCES workflow_runs(id) ON DELETE CASCADE,
    first_history_sequence INTEGER NOT NULL CHECK (first_history_sequence > 0)
);

INSERT INTO dw_group_input_requirements(workflow_run_id, first_history_sequence)
SELECT workflow_run_id, MIN(sequence)
FROM workflow_history_events
WHERE event_type IN ('ActivityScheduled', 'ChildWorkflowScheduled')
    AND json_type(payload, '$.grouped_workflow_turn_inputs_required') = 'true'
GROUP BY workflow_run_id;

UPDATE dw_server_schema SET version=25 WHERE engine='rust-development';
