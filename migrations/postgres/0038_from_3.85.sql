-- From the schema of Server 3.85.0.

-- The time of the run's last event. None of the next ones is earlier, whatever
-- the clock of the Server that writes it says.
ALTER TABLE public.workflow_runs ADD COLUMN last_event_at timestamp(6) without time zone;

UPDATE public.dw_server_schema SET version=38 WHERE engine='rust-development';
