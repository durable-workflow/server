-- Server 3.76.0 (#2140): from the schema of 3.59.0 to 3.75.1.

-- Nothing reads the child summary checkpoints any more (#2129).
DROP TRIGGER IF EXISTS dw_child_summary_history_insert;
DROP TRIGGER IF EXISTS dw_child_summary_history_update;
DROP TRIGGER IF EXISTS dw_child_summary_history_delete;
DROP TRIGGER IF EXISTS dw_child_summary_wait_insert;
DROP TRIGGER IF EXISTS dw_child_summary_wait_update;
DROP TRIGGER IF EXISTS dw_child_summary_wait_delete;
DROP TRIGGER IF EXISTS dw_child_summary_call_insert;
DROP TRIGGER IF EXISTS dw_child_summary_call_update;
DROP TRIGGER IF EXISTS dw_child_summary_call_delete;
DROP TRIGGER IF EXISTS dw_child_summary_link_insert;
DROP TRIGGER IF EXISTS dw_child_summary_link_update;
DROP TRIGGER IF EXISTS dw_child_summary_link_delete;
DROP TRIGGER IF EXISTS dw_child_summary_task_insert;
DROP TRIGGER IF EXISTS dw_child_summary_task_update;
DROP TRIGGER IF EXISTS dw_child_summary_task_delete;
DROP TRIGGER IF EXISTS dw_child_summary_failure_insert;
DROP TRIGGER IF EXISTS dw_child_summary_failure_update;
DROP TRIGGER IF EXISTS dw_child_summary_failure_delete;
DROP TRIGGER IF EXISTS dw_child_summary_signal_insert;
DROP TRIGGER IF EXISTS dw_child_summary_signal_update;
DROP TRIGGER IF EXISTS dw_child_summary_signal_delete;
DROP TRIGGER IF EXISTS dw_child_summary_run_insert;
DROP TRIGGER IF EXISTS dw_child_summary_run_update;
DROP TRIGGER IF EXISTS dw_child_summary_run_delete;
DROP TRIGGER IF EXISTS dw_child_summary_current_insert;
DROP TRIGGER IF EXISTS dw_child_summary_current_update;
DROP TRIGGER IF EXISTS dw_child_summary_current_delete;
DROP TRIGGER IF EXISTS dw_child_summary_summary_insert;
DROP TRIGGER IF EXISTS dw_child_summary_summary_update;
DROP TRIGGER IF EXISTS dw_child_summary_summary_delete;
DROP TABLE IF EXISTS dw_child_summary_checkpoints;

-- The first maintenance pass writes the summary of every open run (#2069).
INSERT INTO dw_run_summary_outbox(run_id) SELECT id FROM workflow_runs WHERE closed_at IS NULL;

UPDATE dw_server_schema SET version=34 WHERE engine='rust-development';
