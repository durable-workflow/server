-- From the schema of Server 3.85.0.

-- The time of the run's last event. None of the next ones is earlier, whatever
-- the clock of the Server that writes it says.
ALTER TABLE workflow_runs ADD COLUMN last_event_at datetime;

UPDATE dw_server_schema SET version=38 WHERE engine='rust-development';
