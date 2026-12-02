-- Native configures the migration connection to UTC before converting TIMESTAMP.
ALTER TABLE workflow_runs
    MODIFY execution_deadline_at DATETIME(6) NULL DEFAULT NULL,
    MODIFY run_deadline_at DATETIME(6) NULL DEFAULT NULL,
    ALGORITHM=COPY;
