-- From the schema of Server 3.85.0, for MySQL and MariaDB. Each statement is one
-- line and changes one table, at once or not at all.

-- The time of the run's last event. None of the next ones is earlier, whatever
-- the clock of the Server that writes it says.
ALTER TABLE workflow_runs ADD COLUMN `last_event_at` timestamp(6) NULL DEFAULT NULL;

-- Which runs have used a worker session. `session_row` is the session's own
-- row, because its ID can be used again by a later one.
CREATE TABLE IF NOT EXISTS dw_worker_session_runs (`workflow_run_id` varchar(26) NOT NULL,`session_id` varchar(255) NOT NULL,`namespace` varchar(128) NOT NULL,`session_row` bigint NOT NULL,PRIMARY KEY (`workflow_run_id`,`session_id`),KEY `dw_worker_session_runs_session` (`namespace`,`session_id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

-- What the workflow knew when its last task left the run waiting.
ALTER TABLE workflow_runs ADD COLUMN `seen_through` int unsigned NOT NULL DEFAULT 0;
