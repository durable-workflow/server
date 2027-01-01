-- From the schema of Server 3.85.0.

-- What the workflow knew when its last task left the run waiting.
ALTER TABLE workflow_runs ADD COLUMN `seen_through` int unsigned NOT NULL DEFAULT 0;
