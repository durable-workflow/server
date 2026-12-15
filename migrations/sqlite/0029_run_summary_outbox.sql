-- Run summaries projected after the transition commits (server#1683,
-- DW_ASYNC_RUN_SUMMARY). SQLite ignores the setting, which needs a second
-- writer; the table keeps the native schema the same on every backend.
CREATE TABLE dw_run_summary_outbox (
    id INTEGER PRIMARY KEY,
    run_id TEXT NOT NULL
);
CREATE INDEX dw_run_summary_outbox_run ON dw_run_summary_outbox (run_id, id);

UPDATE dw_server_schema SET version=29 WHERE engine='rust-development';
