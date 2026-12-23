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

ALTER TABLE workflow_tasks ADD COLUMN blocked_since DATETIME;

-- A run that no worker could replay is tried again by itself now (#2109). Of
-- the runs that are blocked, one task each becomes an open one: one that runs
-- the workflow, before an update's.
UPDATE workflow_tasks SET status='ready',blocked_since=COALESCE(updated_at,leased_at,created_at),
    available_at=datetime('now','+1 minute'),ready_origin_at=datetime('now'),
    leased_at=NULL,lease_owner=NULL,lease_expires_at=NULL,repair_available_at=NULL
WHERE id IN (
    SELECT id FROM (
        SELECT t.id AS id,ROW_NUMBER() OVER (PARTITION BY t.workflow_run_id ORDER BY CASE WHEN json_extract(t.payload,'$.workflow_update_id') IS NULL THEN 0 ELSE 1 END,t.available_at,t.created_at,t.id) AS place
        FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id
        WHERE t.task_type='workflow' AND t.status='failed' AND json_extract(t.payload,'$.replay_blocked')=1 AND r.status IN ('pending','running','waiting')
            AND NOT EXISTS (SELECT 1 FROM workflow_tasks o WHERE o.workflow_run_id=t.workflow_run_id AND o.task_type='workflow' AND o.status IN ('ready','leased') AND json_extract(o.payload,'$.workflow_update_id') IS NULL)
    ) blocked WHERE place=1
);

-- Every change to a summary or a task wrote these, and no query needs them (#2118).
DROP INDEX IF EXISTS wfrs_decl_contract_source_idx;
DROP INDEX IF EXISTS wfrs_decl_entry_mode_idx;
DROP INDEX IF EXISTS wfrs_namespace_sort_idx;
DROP INDEX IF EXISTS workflow_run_summaries_archive_command_id_index;
DROP INDEX IF EXISTS workflow_run_summaries_archived_at_index;
DROP INDEX IF EXISTS workflow_run_summaries_business_key_index;
DROP INDEX IF EXISTS workflow_run_summaries_continue_as_new_recommended_index;
DROP INDEX IF EXISTS workflow_run_summaries_history_budget_pressure_index;
DROP INDEX IF EXISTS workflow_run_summaries_is_current_run_index;
DROP INDEX IF EXISTS workflow_run_summaries_namespace_index;
DROP INDEX IF EXISTS workflow_run_summaries_projection_schema_version_index;
DROP INDEX IF EXISTS workflow_run_summaries_repair_attention_index;
DROP INDEX IF EXISTS workflow_run_summaries_repair_blocked_reason_index;
DROP INDEX IF EXISTS workflow_run_summaries_sort_key_index;
DROP INDEX IF EXISTS workflow_run_summaries_sort_order_index;
DROP INDEX IF EXISTS workflow_run_summaries_status_bucket_index;
DROP INDEX IF EXISTS workflow_run_summaries_status_bucket_started_at_index;
DROP INDEX IF EXISTS workflow_tasks_dispatch_order_index;
DROP INDEX IF EXISTS workflow_tasks_namespace_index;
DROP INDEX IF EXISTS workflow_tasks_prom_metrics_queue_idx;
DROP INDEX IF EXISTS workflow_tasks_sticky_claimed_at_index;
DROP INDEX IF EXISTS workflow_tasks_sticky_replay_mode_index;
DROP INDEX IF EXISTS workflow_tasks_sticky_until_index;
DROP INDEX IF EXISTS workflow_tasks_sticky_worker_id_index;
DROP INDEX IF EXISTS workflow_tasks_workflow_run_id_index;

-- The first maintenance pass writes the summary of every open run (#2069).
INSERT INTO dw_run_summary_outbox(run_id) SELECT id FROM workflow_runs WHERE closed_at IS NULL;

UPDATE dw_server_schema SET version=34 WHERE engine='rust-development';
