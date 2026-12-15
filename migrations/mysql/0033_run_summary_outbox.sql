-- Run summaries projected after the transition commits (server#1683,
-- DW_ASYNC_RUN_SUMMARY). A transition that changes a run's summary inputs
-- inserts one row here instead of projecting the summary under the writer
-- lock. The id is the run's summary version: the projector applies a run's
-- summary only while its version is still the newest row for the run, then
-- deletes the rows up to it. Rows left by a crash are swept by maintenance.
CREATE TABLE dw_run_summary_outbox (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    run_id VARCHAR(26) NOT NULL,
    KEY dw_run_summary_outbox_run (run_id, id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
