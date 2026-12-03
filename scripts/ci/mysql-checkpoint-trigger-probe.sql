-- Exercise every Native child summary checkpoint trigger once (Server #1514).
--
-- Run against a disposable Native MySQL database only: it writes one probe
-- row to each of the nine watched tables and removes it again. Each table's
-- row carries just its NOT NULL columns without defaults plus the watched
-- run key, and foreign key checks are off for this session, so the probe
-- needs no workflow fixture. INSERT, UPDATE and DELETE each fire one AFTER
-- trigger per table, so the probe checkpoint's generation must rise from 0
-- to exactly 27. The final SELECT prints that generation.
SET SESSION FOREIGN_KEY_CHECKS = 0;
SET @run = 'dw1514probe';
DELETE FROM dw_child_summary_checkpoints WHERE run_id = @run;
INSERT INTO dw_child_summary_checkpoints (run_id, generation, verified_generation, history_sequence, group_id)
VALUES (@run, 0, 0, 0, 'probe');

DROP PROCEDURE IF EXISTS dw1514_probe_table;
DELIMITER //
CREATE PROCEDURE dw1514_probe_table(IN watched VARCHAR(64), IN run_key VARCHAR(64))
BEGIN
    SELECT GROUP_CONCAT(CONCAT('`', COLUMN_NAME, '`') ORDER BY ORDINAL_POSITION),
        GROUP_CONCAT(CASE
            WHEN COLUMN_NAME = run_key THEN QUOTE(@run)
            WHEN DATA_TYPE = 'enum' THEN SUBSTRING_INDEX(SUBSTRING(COLUMN_TYPE, 6), ',', 1)
            WHEN DATA_TYPE IN ('json', 'text', 'tinytext', 'mediumtext', 'longtext') THEN '''{}'''
            WHEN DATA_TYPE IN ('char', 'varchar') THEN
                QUOTE(LEFT(CONCAT('p', ORDINAL_POSITION, '-', @run), COALESCE(CHARACTER_MAXIMUM_LENGTH, 26)))
            WHEN DATA_TYPE IN ('binary', 'varbinary', 'blob', 'tinyblob', 'mediumblob', 'longblob') THEN '0x01'
            WHEN DATA_TYPE IN ('datetime', 'timestamp', 'date') THEN 'UTC_TIMESTAMP(6)'
            ELSE '1'
        END ORDER BY ORDINAL_POSITION)
    INTO @columns, @row_values
    FROM information_schema.COLUMNS
    WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = watched
        AND (COLUMN_NAME = run_key
            OR IS_NULLABLE = 'NO' AND COLUMN_DEFAULT IS NULL
                AND EXTRA NOT LIKE '%auto_increment%' AND EXTRA NOT LIKE '%GENERATED%');
    SET @statement = CONCAT('INSERT INTO `', watched, '` (', @columns, ') VALUES (', @row_values, ')');
    PREPARE probe FROM @statement;
    EXECUTE probe;
    DEALLOCATE PREPARE probe;
    -- A matched row fires AFTER UPDATE even when no value changes.
    SET @statement = CONCAT('UPDATE `', watched, '` SET `', run_key, '` = `', run_key, '` WHERE `', run_key, '` = ', QUOTE(@run));
    PREPARE probe FROM @statement;
    EXECUTE probe;
    DEALLOCATE PREPARE probe;
    SET @statement = CONCAT('DELETE FROM `', watched, '` WHERE `', run_key, '` = ', QUOTE(@run));
    PREPARE probe FROM @statement;
    EXECUTE probe;
    DEALLOCATE PREPARE probe;
END//
DELIMITER ;

CALL dw1514_probe_table('workflow_history_events', 'workflow_run_id');
CALL dw1514_probe_table('workflow_run_waits', 'workflow_run_id');
CALL dw1514_probe_table('workflow_child_calls', 'parent_workflow_run_id');
CALL dw1514_probe_table('workflow_links', 'parent_workflow_run_id');
CALL dw1514_probe_table('workflow_tasks', 'workflow_run_id');
CALL dw1514_probe_table('workflow_failures', 'workflow_run_id');
CALL dw1514_probe_table('workflow_signal_records', 'workflow_run_id');
CALL dw1514_probe_table('workflow_instances', 'current_run_id');
CALL dw1514_probe_table('workflow_run_summaries', 'id');
DROP PROCEDURE dw1514_probe_table;

SELECT generation FROM dw_child_summary_checkpoints WHERE run_id = @run;
DELETE FROM dw_child_summary_checkpoints WHERE run_id = @run;
