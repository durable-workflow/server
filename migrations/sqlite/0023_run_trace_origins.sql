CREATE TABLE dw_run_trace_origins (
    workflow_run_id VARCHAR(26) NOT NULL PRIMARY KEY REFERENCES workflow_runs(id) ON DELETE CASCADE,
    trace_parent VARCHAR(55) NOT NULL
);

UPDATE dw_server_schema SET version=23 WHERE engine='rust-development';
