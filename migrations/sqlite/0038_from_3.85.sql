-- From the schema of Server 3.85.0.

-- What the workflow knew when its last task left the run waiting.
ALTER TABLE workflow_runs ADD COLUMN seen_through INTEGER NOT NULL DEFAULT 0;

UPDATE dw_server_schema SET version=38 WHERE engine='rust-development';
