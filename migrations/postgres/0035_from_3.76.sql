-- From the schema of Server 3.76.0.

-- Tables of the PHP Server that nothing uses (#2103).
DROP TABLE IF EXISTS public.jobs;
DROP TABLE IF EXISTS public.failed_jobs;

-- Records of offered workflow tasks. Accepted tasks are leases in workflow_tasks.
DELETE FROM public.dw_query_cache WHERE "key" LIKE 'dw-native-offer-%';

-- 3.76.0 closed a session for good when its worker only restarted, and didn't
-- record why it was closed (#2196).
UPDATE public.workflow_worker_sessions SET status='orphaned',failure_reason='worker_shutdown',closed_at=NULL WHERE status='closed' AND allow_reacquire_after_failure;

-- Another index of the same table begins with the same columns (#2167).
DROP INDEX IF EXISTS public.activity_attempts_activity_execution_id_index;
DROP INDEX IF EXISTS public.activity_executions_workflow_run_id_index;
DROP INDEX IF EXISTS public.runtime_external_payloads_namespace_index;
DROP INDEX IF EXISTS public.search_attribute_definitions_namespace_index;
DROP INDEX IF EXISTS public.child_calls_parent_status;
DROP INDEX IF EXISTS public.workflow_child_calls_parent_workflow_run_id_index;
DROP INDEX IF EXISTS public.workflow_child_calls_resolved_child_instance_id_index;
DROP INDEX IF EXISTS public.workflow_commands_workflow_instance_id_index;
DROP INDEX IF EXISTS public.workflow_durable_stream_items_workflow_run_id_index;
DROP INDEX IF EXISTS public.workflow_durable_streams_namespace_index;
DROP INDEX IF EXISTS public.workflow_durable_streams_workflow_run_id_index;
DROP INDEX IF EXISTS public.workflow_history_events_workflow_run_id_index;
DROP INDEX IF EXISTS public.workflow_inbound_stream_items_namespace_index;
DROP INDEX IF EXISTS public.workflow_inbound_streams_namespace_index;
DROP INDEX IF EXISTS public.workflow_links_parent_workflow_run_id_index;
DROP INDEX IF EXISTS public.wf_msgs_instance_stream_seq;
DROP INDEX IF EXISTS public.workflow_messages_stream_key_index;
DROP INDEX IF EXISTS public.workflow_messages_target_workflow_instance_id_index;
DROP INDEX IF EXISTS public.workflow_messages_workflow_instance_id_index;
DROP INDEX IF EXISTS public.workflow_messages_workflow_run_id_index;
DROP INDEX IF EXISTS public.workflow_run_lineage_entries_workflow_instance_id_index;
DROP INDEX IF EXISTS public.workflow_run_lineage_entries_workflow_run_id_index;
DROP INDEX IF EXISTS public.workflow_run_timeline_entries_workflow_instance_id_index;
DROP INDEX IF EXISTS public.workflow_run_timeline_entries_workflow_run_id_index;
DROP INDEX IF EXISTS public.workflow_run_timer_entries_workflow_instance_id_index;
DROP INDEX IF EXISTS public.workflow_run_timer_entries_workflow_run_id_index;
DROP INDEX IF EXISTS public.workflow_run_timers_workflow_run_id_index;
DROP INDEX IF EXISTS public.workflow_run_waits_workflow_instance_id_index;
DROP INDEX IF EXISTS public.workflow_run_waits_workflow_run_id_index;
DROP INDEX IF EXISTS public.workflow_runs_namespace_index;
DROP INDEX IF EXISTS public.workflow_runs_workflow_instance_id_index;
DROP INDEX IF EXISTS public.wf_schedule_history_namespace_idx;
DROP INDEX IF EXISTS public.wf_schedule_history_workflow_schedule_idx;
DROP INDEX IF EXISTS public.workflow_schedules_namespace_index;
DROP INDEX IF EXISTS public.workflow_search_attributes_workflow_instance_id_index;
DROP INDEX IF EXISTS public.workflow_search_attributes_workflow_run_id_index;
DROP INDEX IF EXISTS public.wf_service_calls_caller_namespace_idx;
DROP INDEX IF EXISTS public.wf_service_calls_namespace_idx;
DROP INDEX IF EXISTS public.wf_service_calls_target_namespace_idx;
DROP INDEX IF EXISTS public.wf_service_endpoints_namespace_idx;
DROP INDEX IF EXISTS public.wf_service_ops_namespace_idx;
DROP INDEX IF EXISTS public.wf_services_namespace_idx;
DROP INDEX IF EXISTS public.workflow_update_validation_tasks_namespace_index;

UPDATE public.dw_server_schema SET version=35 WHERE engine='rust-development';
