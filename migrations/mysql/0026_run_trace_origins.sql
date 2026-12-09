CREATE TABLE dw_run_trace_origins (
    workflow_run_id VARCHAR(26) NOT NULL PRIMARY KEY,
    trace_parent VARCHAR(55) NOT NULL,
    CONSTRAINT dw_run_trace_origins_run FOREIGN KEY (workflow_run_id) REFERENCES workflow_runs(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
