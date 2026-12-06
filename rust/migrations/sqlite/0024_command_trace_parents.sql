CREATE TABLE dw_command_trace_parents (
    command_id VARCHAR(26) NOT NULL PRIMARY KEY REFERENCES workflow_commands(id) ON DELETE CASCADE,
    trace_parent VARCHAR(55) NOT NULL,
    grant_task_id VARCHAR(26),
    grant_attempt BIGINT,
    grant_incarnation_digest VARCHAR(64)
);

UPDATE dw_server_schema SET version=24 WHERE engine='rust-development';
