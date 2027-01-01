-- From the schema of Server 3.82.0 to 3.84.0.

-- Tables, columns and indexes that nothing uses (#2366).
DROP TABLE public.workflow_messages;
DROP TABLE public.workflow_run_timeline_entries;
DROP TABLE public.workflow_run_lineage_entries;
DROP TABLE public.workflow_run_timer_entries;
DROP TABLE public.workflow_child_projection_repairs;
DROP TABLE public.workflow_worker_compatibility_heartbeats;
DROP TABLE public.migrations;

DROP INDEX public.dw_child_supervisions_link;
DROP INDEX public.runtime_credentials_expires_at_index;
DROP INDEX public.runtime_credentials_tenant_index;
DROP INDEX public.child_calls_child_parent;
DROP INDEX public.workflow_child_calls_resolved_child_run_id_index;
DROP INDEX public.workflow_commands_source_index;
DROP INDEX public.workflow_durable_streams_status_index;
DROP INDEX public.workflow_durable_streams_workflow_instance_id_index;
DROP INDEX public.workflow_failures_failure_category_index;
DROP INDEX public.workflow_inbound_stream_items_consumed_task_id_index;
DROP INDEX public.workflow_inbound_streams_waiting_run_id_index;
DROP INDEX public.workflow_inbound_streams_cleanup_blocked_run_id_index;
DROP INDEX public.workflow_instances_business_key_index;
DROP INDEX public.workflow_run_waits_command_id_index;
DROP INDEX public.workflow_run_waits_history_authority_index;
DROP INDEX public.workflow_run_waits_resume_source_kind_index;
DROP INDEX public.workflow_run_waits_target_name_index;
DROP INDEX public.workflow_run_waits_task_backed_index;
DROP INDEX public.workflow_runs_archive_command_id_index;
DROP INDEX public.workflow_runs_archived_at_index;
DROP INDEX public.workflow_runs_business_key_index;
DROP INDEX public.workflow_runs_import_dedupe_key_index;
DROP INDEX public.workflow_runs_import_id_index;
DROP INDEX public.workflow_runs_imported_at_index;
DROP INDEX public.wf_schedule_history_instance_idx;
DROP INDEX public.wf_schedule_history_run_idx;
DROP INDEX public.workflow_search_attributes_value_bool_index;
DROP INDEX public.workflow_search_attributes_value_datetime_index;
DROP INDEX public.workflow_search_attributes_value_float_index;
DROP INDEX public.workflow_search_attributes_value_int_index;
DROP INDEX public.workflow_search_attributes_value_keyword_index;
DROP INDEX public.workflow_search_attrs_key_datetime;
DROP INDEX public.workflow_search_attrs_key_float;
DROP INDEX public.wf_service_calls_principal_subject_idx;
DROP INDEX public.wf_service_calls_linked_instance_idx;
DROP INDEX public.wf_service_calls_linked_update_idx;
DROP INDEX public.wf_service_calls_mode_idx;
DROP INDEX public.wf_service_calls_outcome_category_idx;
DROP INDEX public.wf_service_calls_policy_idx;
DROP INDEX public.wf_service_ops_binding_kind_idx;
DROP INDEX public.wf_service_ops_mode_idx;
DROP INDEX public.workflow_signal_records_outcome_index;
DROP INDEX public.workflow_signal_records_signal_wait_id_index;
DROP INDEX public.workflow_signal_records_workflow_sequence_index;
DROP INDEX public.workflow_update_validation_tasks_update_name_index;
DROP INDEX public.workflow_update_validation_tasks_workflow_instance_id_index;
DROP INDEX public.workflow_update_validation_tasks_workflow_type_index;
DROP INDEX public.workflow_updates_failure_id_index;
DROP INDEX public.workflow_updates_outcome_index;
DROP INDEX public.workflow_updates_update_name_index;

ALTER TABLE public.dw_child_supervisions DROP COLUMN transferred_from_workflow_run_id;
ALTER TABLE public.dw_external_payload_deletions DROP COLUMN attempts;
ALTER TABLE public.dw_run_command_contracts DROP COLUMN workflow_type, DROP COLUMN workflow_task_id;
ALTER TABLE public.runtime_external_payloads DROP COLUMN last_fetched_at;
ALTER TABLE public.workflow_child_calls DROP COLUMN requested_child_id, DROP COLUMN connection, DROP COLUMN compatibility, DROP COLUMN cancellation_propagation, DROP COLUMN result_payload_reference, DROP COLUMN failure_reference, DROP COLUMN scheduled_at;
ALTER TABLE public.workflow_durable_stream_items DROP COLUMN payload_reference;
ALTER TABLE public.workflow_durable_streams DROP COLUMN metadata;
ALTER TABLE public.workflow_history_events DROP COLUMN recorded_at_utc;
ALTER TABLE public.workflow_inbound_stream_items DROP COLUMN consumed_task_id;
ALTER TABLE public.workflow_inbound_streams DROP COLUMN cleanup_blocked_at, DROP COLUMN cleanup_blocked_reason, DROP COLUMN cleanup_blocked_run_id;
ALTER TABLE public.workflow_instances DROP COLUMN reserved_at;
ALTER TABLE public.workflow_run_waits DROP COLUMN history_unsupported_reason, DROP COLUMN payload;
ALTER TABLE public.workflow_runs DROP COLUMN import_contract_version;
ALTER TABLE public.workflow_schedules DROP COLUMN visibility_labels, DROP COLUMN connection, DROP COLUMN queue;
ALTER TABLE public.workflow_service_endpoints DROP COLUMN boundary_policy;
ALTER TABLE public.workflow_services DROP COLUMN boundary_policy;
ALTER TABLE public.workflow_update_validation_tasks DROP COLUMN workflow_definition_fingerprint, DROP COLUMN approved_at;
ALTER TABLE public.workflow_worker_build_id_rollouts DROP COLUMN required_compatibility, DROP COLUMN recorded_fingerprint, DROP COLUMN compatibility_policy;

-- A poll looks up each type that the worker supports at its own place in the index (#2384).
ALTER TABLE public.workflow_tasks ADD COLUMN type character varying(255) DEFAULT ''::character varying NOT NULL;
DROP INDEX public.dw_workflow_tasks_poll;
DROP INDEX public.workflow_tasks_fairness_class_index;
DROP INDEX public.workflow_tasks_namespace_index;
DROP INDEX public.dw_workflow_tasks_scoped_dispatch;
CREATE INDEX dw_workflow_tasks_type ON public.workflow_tasks USING btree (namespace, queue, task_type, type, compatibility, priority, available_at, id) WHERE status='ready';
UPDATE public.workflow_tasks SET type=COALESCE(CASE task_type WHEN 'workflow' THEN (SELECT r.workflow_type FROM public.workflow_runs r WHERE r.id=workflow_run_id) ELSE (SELECT a.activity_type FROM public.activity_executions a WHERE a.id=payload->>'activity_execution_id') END,''),compatibility=COALESCE(NULLIF(compatibility,''),(SELECT NULLIF(r.compatibility,'') FROM public.workflow_runs r WHERE r.id=workflow_run_id)),available_at=COALESCE(available_at,created_at) WHERE status IN ('ready','leased') AND task_type IN ('workflow','activity');
UPDATE public.workflow_tasks SET last_claim_error='The Server can''t tell which type this task has, so no worker gets it.',last_claim_failed_at=now() AT TIME ZONE 'utc' WHERE type='' AND status IN ('ready','leased') AND task_type IN ('workflow','activity');

-- The order of the waits is the order of their times (#2392).
DROP INDEX public.workflow_run_waits_run_status_position_index;
ALTER TABLE public.workflow_run_waits DROP COLUMN "position";
CREATE INDEX workflow_run_waits_run_status_index ON public.workflow_run_waits USING btree (workflow_run_id, status);

UPDATE public.dw_server_schema SET version=37 WHERE engine='rust-development';
