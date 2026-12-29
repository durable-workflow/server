-- From the schema of Server 3.77.0 to 3.81.0.

-- Most queries ask for one kind of event of a run. Without this index each of them
-- read the run's whole history.
CREATE INDEX workflow_history_events_run_id_event_type_sequence_index ON public.workflow_history_events USING btree (workflow_run_id, event_type, sequence);
DROP INDEX public.workflow_history_events_workflow_command_id_index;

UPDATE public.dw_server_schema SET version=36 WHERE engine='rust-development';
