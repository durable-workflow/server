-- Store run deadlines beyond 2038 as UTC DATETIME (server#1486). Native runs
-- this on a +00:00 session so each converted TIMESTAMP keeps its instant.
ALTER TABLE workflow_runs
    MODIFY execution_deadline_at DATETIME(6) NULL DEFAULT NULL,
    MODIFY run_deadline_at DATETIME(6) NULL DEFAULT NULL,
    ALGORITHM=COPY;
