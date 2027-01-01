-- From the schema of Server 3.82.0 to 3.84.0, for MySQL and MariaDB. Each statement
-- changes one table, at once or not at all.

DROP TABLE IF EXISTS workflow_messages,workflow_run_timeline_entries,workflow_run_lineage_entries,workflow_run_timer_entries,workflow_child_projection_repairs,workflow_worker_compatibility_heartbeats,migrations;
ALTER TABLE dw_child_supervisions DROP INDEX dw_child_supervisions_link,DROP COLUMN `transferred_from_workflow_run_id`;
ALTER TABLE dw_external_payload_deletions DROP COLUMN `attempts`;
ALTER TABLE dw_run_command_contracts DROP COLUMN `workflow_type`,DROP COLUMN `workflow_task_id`;
ALTER TABLE runtime_credentials DROP INDEX runtime_credentials_expires_at_index,DROP INDEX runtime_credentials_tenant_index;
ALTER TABLE runtime_external_payloads DROP COLUMN `last_fetched_at`;
ALTER TABLE workflow_child_calls DROP INDEX child_calls_child_parent,DROP INDEX workflow_child_calls_resolved_child_run_id_index,DROP COLUMN `requested_child_id`,DROP COLUMN `connection`,DROP COLUMN `compatibility`,DROP COLUMN `cancellation_propagation`,DROP COLUMN `result_payload_reference`,DROP COLUMN `failure_reference`,DROP COLUMN `scheduled_at`;
ALTER TABLE workflow_commands DROP INDEX workflow_commands_source_index;
ALTER TABLE workflow_durable_stream_items DROP COLUMN `payload_reference`;
ALTER TABLE workflow_durable_streams DROP INDEX workflow_durable_streams_status_index,DROP INDEX workflow_durable_streams_workflow_instance_id_index,DROP COLUMN `metadata`;
ALTER TABLE workflow_failures DROP INDEX workflow_failures_failure_category_index;
ALTER TABLE workflow_history_events DROP COLUMN `recorded_at_utc`;
ALTER TABLE workflow_inbound_stream_items DROP INDEX workflow_inbound_stream_items_consumed_task_id_index,DROP COLUMN `consumed_task_id`;
ALTER TABLE workflow_inbound_streams DROP INDEX workflow_inbound_streams_waiting_run_id_index,DROP INDEX workflow_inbound_streams_cleanup_blocked_run_id_index,DROP COLUMN `cleanup_blocked_at`,DROP COLUMN `cleanup_blocked_reason`,DROP COLUMN `cleanup_blocked_run_id`;
ALTER TABLE workflow_instances DROP INDEX workflow_instances_business_key_index,DROP COLUMN `reserved_at`;
ALTER TABLE workflow_run_waits DROP INDEX workflow_run_waits_run_status_position_index,ADD KEY `workflow_run_waits_run_status_index` (`workflow_run_id`,`status`),DROP COLUMN `position`,DROP INDEX workflow_run_waits_command_id_index,DROP INDEX workflow_run_waits_history_authority_index,DROP INDEX workflow_run_waits_resume_source_kind_index,DROP INDEX workflow_run_waits_target_name_index,DROP INDEX workflow_run_waits_task_backed_index,DROP COLUMN `history_unsupported_reason`,DROP COLUMN `payload`;
ALTER TABLE workflow_runs DROP INDEX workflow_runs_archive_command_id_index,DROP INDEX workflow_runs_archived_at_index,DROP INDEX workflow_runs_business_key_index,DROP INDEX workflow_runs_import_dedupe_key_index,DROP INDEX workflow_runs_import_id_index,DROP INDEX workflow_runs_imported_at_index,DROP COLUMN `import_contract_version`;
ALTER TABLE workflow_schedule_history_events DROP INDEX wf_schedule_history_instance_idx,DROP INDEX wf_schedule_history_run_idx;
ALTER TABLE workflow_schedules DROP COLUMN `visibility_labels`,DROP COLUMN `connection`,DROP COLUMN `queue`;
ALTER TABLE workflow_search_attributes DROP INDEX workflow_search_attributes_value_bool_index,DROP INDEX workflow_search_attributes_value_datetime_index,DROP INDEX workflow_search_attributes_value_float_index,DROP INDEX workflow_search_attributes_value_int_index,DROP INDEX workflow_search_attributes_value_keyword_index,DROP INDEX workflow_search_attrs_key_datetime,DROP INDEX workflow_search_attrs_key_float;
ALTER TABLE workflow_service_calls DROP INDEX wf_service_calls_principal_subject_idx,DROP INDEX wf_service_calls_linked_instance_idx,DROP INDEX wf_service_calls_linked_update_idx,DROP INDEX wf_service_calls_mode_idx,DROP INDEX wf_service_calls_outcome_category_idx,DROP INDEX wf_service_calls_policy_idx;
ALTER TABLE workflow_service_endpoints DROP COLUMN `boundary_policy`;
ALTER TABLE workflow_service_operations DROP INDEX wf_service_ops_binding_kind_idx,DROP INDEX wf_service_ops_mode_idx;
ALTER TABLE workflow_services DROP COLUMN `boundary_policy`;
ALTER TABLE workflow_signal_records DROP INDEX workflow_signal_records_outcome_index,DROP INDEX workflow_signal_records_signal_wait_id_index,DROP INDEX workflow_signal_records_workflow_sequence_index;
ALTER TABLE workflow_update_validation_tasks DROP INDEX workflow_update_validation_tasks_update_name_index,DROP INDEX workflow_update_validation_tasks_workflow_instance_id_index,DROP INDEX workflow_update_validation_tasks_workflow_type_index,DROP COLUMN `workflow_definition_fingerprint`,DROP COLUMN `approved_at`;
ALTER TABLE workflow_updates DROP INDEX workflow_updates_failure_id_index,DROP INDEX workflow_updates_outcome_index,DROP INDEX workflow_updates_update_name_index;
ALTER TABLE workflow_worker_build_id_rollouts DROP COLUMN `required_compatibility`,DROP COLUMN `recorded_fingerprint`,DROP COLUMN `compatibility_policy`;
ALTER TABLE workflow_tasks ADD COLUMN `type` varchar(255) COLLATE utf8mb4_bin NOT NULL DEFAULT '',DROP INDEX dw_workflow_tasks_poll,DROP INDEX dw_workflow_tasks_scoped_dispatch,DROP INDEX workflow_tasks_fairness_class_index,DROP INDEX workflow_tasks_namespace_index,DROP INDEX workflow_tasks_namespace_queue_status_idx,ADD KEY `dw_workflow_tasks_type` (`namespace`,`queue`,`task_type`(16),`status`(16),`type`(64),`compatibility`(64),`priority`,`available_at`,`id`);
UPDATE workflow_tasks SET type=COALESCE(CASE task_type WHEN 'workflow' THEN (SELECT r.workflow_type FROM workflow_runs r WHERE r.id=workflow_run_id) ELSE (SELECT a.activity_type FROM activity_executions a WHERE a.id=CONVERT(JSON_UNQUOTE(JSON_EXTRACT(payload,'$.activity_execution_id')) USING utf8mb4) COLLATE utf8mb4_unicode_ci) END,''),compatibility=COALESCE(NULLIF(compatibility,''),(SELECT NULLIF(r.compatibility,'') FROM workflow_runs r WHERE r.id=workflow_run_id)),available_at=COALESCE(available_at,created_at) WHERE status IN ('ready','leased') AND task_type IN ('workflow','activity');
UPDATE workflow_tasks SET last_claim_error='The Server can''t tell which type this task has, so no worker gets it.',last_claim_failed_at=UTC_TIMESTAMP(6) WHERE type='' AND status IN ('ready','leased') AND task_type IN ('workflow','activity');
