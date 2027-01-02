-- From the schema of Server 3.85.0.

-- The time of the run's last event. None of the next ones is earlier, whatever
-- the clock of the Server that writes it says.
ALTER TABLE public.workflow_runs ADD COLUMN last_event_at timestamp(6) without time zone;

-- Which runs have used a worker session. `session_row` is the session's own
-- row, because its ID can be used again by a later one.
CREATE TABLE public.dw_worker_session_runs (
    workflow_run_id character varying(26) NOT NULL,
    session_id text NOT NULL,
    namespace text NOT NULL,
    session_row bigint NOT NULL,
    PRIMARY KEY (workflow_run_id, session_id)
);

CREATE INDEX dw_worker_session_runs_session ON public.dw_worker_session_runs USING btree (namespace, session_id);

-- What the workflow knew when its last task left the run waiting.
ALTER TABLE public.workflow_runs ADD COLUMN seen_through integer DEFAULT 0 NOT NULL;

UPDATE public.dw_server_schema SET version=38 WHERE engine='rust-development';
