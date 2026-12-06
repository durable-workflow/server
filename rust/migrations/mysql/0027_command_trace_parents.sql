CREATE TABLE dw_command_trace_parents (
    command_id VARCHAR(26) NOT NULL PRIMARY KEY,
    trace_parent VARCHAR(55) NOT NULL,
    grant_task_id VARCHAR(26),
    grant_attempt BIGINT,
    grant_incarnation_digest VARCHAR(64),
    CONSTRAINT dw_command_trace_parents_command FOREIGN KEY (command_id) REFERENCES workflow_commands(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
