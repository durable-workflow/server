//! Typed storage differences for one shared native execution state machine.
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;
use sqlx::{Database, Encode, MySql, Pool, Postgres, Row, Sqlite, Transaction, Type, types::Json};
use std::borrow::Cow;

use super::{Result, mysql, postgres, report_columns::json_with_nul, schema, schema_upgrade};

/// Runs that have answered their cancellation although an activity is still
/// held. Whatever answers releases them, so there should be none. `$made_for`
/// reads what the open task `w` was made for: as in `turn_open`, one for an
/// update that no worker has yet doesn't count.
macro_rules! forgotten_holds_sql {
    ($made_for:expr) => {
        concat!("SELECT DISTINCT r.id FROM workflow_runs r JOIN workflow_tasks t ON t.workflow_run_id=r.id \
            WHERE r.status IN ('pending','running','waiting') AND r.cancellation_request_command_id IS NOT NULL AND r.cancellation_deadline_at>$1 \
            AND t.task_type='activity' AND t.status='ready' AND t.available_at=r.cancellation_deadline_at \
            AND (r.cancellation_delivered_at IS NOT NULL OR NOT EXISTS (SELECT 1 FROM workflow_tasks w WHERE w.workflow_run_id=r.id \
                AND w.task_type='workflow' AND (w.status='leased' OR w.status='ready' AND COALESCE(", $made_for, ",'')<>'workflow_update'))) LIMIT 100")
    };
}

/// Redrive's copy of the source run's memos and search attributes, with the
/// dialect's quoting of the `key` column.
macro_rules! memo_redrive_copy {
    ($key:literal) => {
        concat!("INSERT INTO workflow_memos(workflow_run_id,workflow_instance_id,", $key,
            ",value,upserted_at_sequence,inherited_from_parent,created_at,updated_at,portable_value,portable_value_sequence) SELECT $1,workflow_instance_id,",
            $key, ",value,upserted_at_sequence,inherited_from_parent,$2,$3,portable_value,portable_value_sequence FROM workflow_memos WHERE workflow_run_id=$4")
    };
}
macro_rules! search_attribute_redrive_copy {
    ($key:literal) => {
        concat!("INSERT INTO workflow_search_attributes(workflow_run_id,workflow_instance_id,", $key,
            ",type,value_string,value_keyword,value_keyword_list,value_int,value_float,value_bool,value_datetime,upserted_at_sequence,inherited_from_parent,created_at,updated_at) SELECT $1,workflow_instance_id,",
            $key, ",type,value_string,value_keyword,value_keyword_list,value_int,value_float,value_bool,value_datetime,upserted_at_sequence,inherited_from_parent,$2,$3 FROM workflow_search_attributes WHERE workflow_run_id=$4")
    };
}

macro_rules! sqlite_task_candidates_sql {
    ($limit:literal) => {
        concat!(r#"
WITH utc_tasks AS (
    SELECT t.*,
        replace(replace(replace(t.available_at,'T',' '),'Z',''),'+00:00','') AS _dw_available_utc,
        replace(replace(replace(t.lease_expires_at,'T',' '),'Z',''),'+00:00','') AS _dw_lease_utc
    FROM workflow_tasks t WHERE t.namespace=$1 AND t.queue=$2 AND t.task_type=$3 AND t.status IN ('ready','leased')
), ordered_tasks AS (
    SELECT *,
        rtrim(rtrim(CASE WHEN length(_dw_available_utc)=19 THEN _dw_available_utc||'.0' ELSE _dw_available_utc END,'0'),'.') AS _dw_available_order,
        rtrim(rtrim(CASE WHEN length(_dw_lease_utc)=19 THEN _dw_lease_utc||'.0' ELSE _dw_lease_utc END,'0'),'.') AS _dw_lease_order
    FROM utc_tasks
)
SELECT t.*,r.workflow_type FROM ordered_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id
WHERE (r.status IN ('pending','running','waiting') OR (r.status='cancelled' AND t.task_type='activity'))
    AND (t.status='ready' OR (t.status='leased' AND t.task_type='workflow' AND t._dw_lease_order<=rtrim(rtrim($4,'0'),'.')))
    AND (t.available_at IS NULL OR t._dw_available_order<=rtrim(rtrim($5,'0'),'.'))
    AND (COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,'')) IS NULL OR COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,''))=$6)
    AND (t.task_type<>'workflow' OR NOT EXISTS (
        SELECT 1 FROM workflow_tasks o WHERE o.workflow_run_id=t.workflow_run_id AND o.task_type='workflow' AND o.status='leased' AND o.id<>t.id
            AND rtrim(rtrim(CASE WHEN length(replace(replace(replace(o.lease_expires_at,'T',' '),'Z',''),'+00:00',''))=19 THEN replace(replace(replace(o.lease_expires_at,'T',' '),'Z',''),'+00:00','')||'.0' ELSE replace(replace(replace(o.lease_expires_at,'T',' '),'Z',''),'+00:00','') END,'0'),'.')>rtrim(rtrim($7,'0'),'.')))
ORDER BY t.priority,t._dw_available_order,t.id LIMIT "#, $limit, "\n")
    };
}

macro_rules! sqlite_activity_task_candidates_sql {
    ($limit:literal) => {
        concat!(r#"
WITH utc_tasks AS (
    SELECT t.*,
        replace(replace(replace(t.available_at,'T',' '),'Z',''),'+00:00','') AS _dw_available_utc
    FROM workflow_tasks t WHERE t.namespace=$1 AND t.queue=$2 AND t.task_type='activity' AND t.status='ready'
), ordered_tasks AS (
    SELECT *,
        rtrim(rtrim(CASE WHEN length(_dw_available_utc)=19 THEN _dw_available_utc||'.0' ELSE _dw_available_utc END,'0'),'.') AS _dw_available_order
    FROM utc_tasks
)
SELECT t.*,r.workflow_type FROM ordered_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id
WHERE r.status IN ('pending','running','waiting','cancelled')
    AND (t.available_at IS NULL OR t._dw_available_order<=rtrim(rtrim($3,'0'),'.'))
    AND (COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,'')) IS NULL OR COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,''))=$4)
ORDER BY t.priority,t._dw_available_order,t.id LIMIT "#, $limit, "\n")
    };
}

/// How long a pre-checkout ping waits for the database (Server #1355).
pub(super) const CHECKOUT_PING_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);

/// How long a connection handed out after an unanswered ping may go without
/// any reply before its read fails and it is discarded (Server #1355). Above
/// the transition queue deadline (30 s) plus the pool's acquisition deadline
/// (5 s), so waiting out a stall that short is never cut off by it.
pub(super) const UNANSWERED_PING_REPLY_BOUND: std::time::Duration = std::time::Duration::from_secs(45);

/// How long a runtime pool connection may wait for each reply to a statement
/// before the statement fails and the connection is discarded (Server #1368).
/// A peer that went silent without a reset (common in an HA failover) would
/// otherwise hold the request until the operating system gives up on it.
///
/// It must exceed the longest legitimate wait for a reply:
/// - PostgreSQL ends every statement on these connections after 30 s
///   (`statement_timeout`, which includes `lock_timeout`), first-start
///   migrations included, so a healthy server always replies within 30 s.
/// - MySQL and MariaDB refuse lock waits after 5 s (`lock_wait_timeout`,
///   `innodb_lock_wait_timeout`), and runtime batches are bounded. The two
///   transactions without a row bound, the namespace delete and the per-run
///   retention prune, lift the bound on MySQL
///   ([`Backend::lift_statement_reply_bound`]). Other MySQL statements, such
///   as operator aggregates over very large namespaces, keep it, as
///   PostgreSQL's `statement_timeout` already bounds them at 30 s.
/// - Like [`UNANSWERED_PING_REPLY_BOUND`] it is above the transition queue
///   deadline (30 s) plus the acquisition deadline (5 s), so a statement
///   waiting out a stall that short is never cut off by it.
pub(super) const STATEMENT_REPLY_BOUND: std::time::Duration = std::time::Duration::from_secs(45);

/// How long a connection returning to the pool may wait for each reply: the
/// MySQL session reset and SQLx's release ping (Server #1368). A silent peer
/// otherwise kept the connection's pool slot, and a held poll's budget slot
/// with it, until the operating system gave up on the peer. A healthy
/// release is one round trip, and cutting one short only costs a reconnect,
/// so it matches the pool's acquisition deadline (5 s, as MySQL's session
/// reset already does): well below the transition queue deadline (30 s), so
/// a slot held by a release on a silent peer frees before queued claims give
/// up.
pub(super) const RELEASE_REPLY_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

/// The reply bounds of a runtime pool's connections (tests shorten them).
#[derive(Clone, Copy, Debug)]
pub(super) struct ReplyBounds {
    pub(super) ping_budget: std::time::Duration,
    pub(super) unanswered_ping: std::time::Duration,
    pub(super) statement: std::time::Duration,
    pub(super) release: std::time::Duration,
}

impl ReplyBounds {
    pub(super) const RUNTIME: Self = Self {
        ping_budget: CHECKOUT_PING_BUDGET,
        unanswered_ping: UNANSWERED_PING_REPLY_BOUND,
        statement: STATEMENT_REPLY_BOUND,
        release: RELEASE_REPLY_BOUND,
    };
}

/// A connection whose waits for a reply can be bounded. The vendored MySQL
/// and PostgreSQL drivers do; SQLite never waits on a network.
pub(super) trait ReplyBound {
    fn bound_replies_after_unanswered_ping(&mut self, within: std::time::Duration);
    /// Every later read must receive its next packet within `timeout`, or
    /// fails and poisons the connection (Server #1368).
    fn set_reply_timeout(&mut self, timeout: Option<std::time::Duration>);
}

impl ReplyBound for sqlx::MySqlConnection {
    fn bound_replies_after_unanswered_ping(&mut self, within: std::time::Duration) {
        self.bound_unanswered_replies(within);
    }
    fn set_reply_timeout(&mut self, timeout: Option<std::time::Duration>) {
        sqlx::MySqlConnection::set_reply_timeout(self, timeout);
    }
}

impl ReplyBound for sqlx::PgConnection {
    fn bound_replies_after_unanswered_ping(&mut self, within: std::time::Duration) {
        self.bound_unanswered_replies(within);
    }
    fn set_reply_timeout(&mut self, timeout: Option<std::time::Duration>) {
        sqlx::PgConnection::set_reply_timeout(self, timeout);
    }
}

impl ReplyBound for sqlx::SqliteConnection {
    fn bound_replies_after_unanswered_ping(&mut self, _within: std::time::Duration) {}
    fn set_reply_timeout(&mut self, _timeout: Option<std::time::Duration>) {}
}

/// SQLx 0.9 checks connections before returning them to the idle queue.
/// Recheck after one second idle instead of repeating that check immediately.
/// A connection lost during the shorter window can fail its first statement;
/// this hook never retries a statement or an uncertain commit.
///
/// The ping runs inside SQLx's acquisition deadline, so during a database
/// stall an unbounded ping turned a free connection into a typed pool timeout
/// (Server #1355). A dead connection fails its ping at once and is replaced
/// as before. A ping the database has not answered within
/// [`CHECKOUT_PING_BUDGET`] hands the connection out: the request then waits
/// on its own statements, as a request already in flight does, and the
/// acquisition deadline keeps counting only the wait for a free connection.
/// The unanswered ping stays a pending reply that the connection's next
/// command reads first (each driver tracks it), so the session stays in step.
/// A peer lost without a reset never answers it, so the connection must see
/// a reply within [`UNANSWERED_PING_REPLY_BOUND`] or its read fails and it is
/// discarded, instead of holding the request until the operating system
/// gives up on the peer.
///
/// Each checkout also restores the statement reply bound
/// ([`STATEMENT_REPLY_BOUND`]) that the release left at
/// [`RELEASE_REPLY_BOUND`] (Server #1368).
pub(super) fn test_idle_connections<DB: Database>(
    options: sqlx::pool::PoolOptions<DB>,
) -> sqlx::pool::PoolOptions<DB>
where
    DB::Connection: ReplyBound,
{
    test_idle_connections_within(options, ReplyBounds::RUNTIME)
}

/// [`test_idle_connections`] with explicit bounds (tests shorten them).
pub(super) fn test_idle_connections_within<DB: Database>(
    options: sqlx::pool::PoolOptions<DB>,
    bounds: ReplyBounds,
) -> sqlx::pool::PoolOptions<DB>
where
    DB::Connection: ReplyBound,
{
    options
        .test_before_acquire(false)
        .before_acquire(move |connection, metadata| {
            Box::pin(async move {
                connection.set_reply_timeout(Some(bounds.statement));
                if metadata.idle_for >= std::time::Duration::from_secs(1) {
                    match tokio::time::timeout(bounds.ping_budget, sqlx::Connection::ping(connection)).await {
                        Ok(answered) => answered?,
                        Err(_) => connection.bound_replies_after_unanswered_ping(bounds.unanswered_ping),
                    }
                }
                Ok(true)
            })
        })
}

// The external payloads held by history: side effects, child results, child
// workflow arguments (Server #2042) and, in a run a redrive started, the
// activity results it reuses, which have no `activity_executions` row there.
macro_rules! history_payload_references {
    ($result_ref:expr, $arguments_ref:expr, $column:literal) => {
        concat!("SELECT h.payload FROM workflow_runs r JOIN workflow_history_events h ON h.workflow_run_id=r.id WHERE ",
            $column, "=$1 AND (((h.event_type IN ('SideEffectRecorded','ChildRunCompleted') OR (h.event_type='ActivityCompleted' AND r.run_number>1)) AND ",
            $result_ref, " IS NOT NULL) OR (h.event_type='ChildWorkflowScheduled' AND ", $arguments_ref, " IS NOT NULL))")
    };
}

macro_rules! retained_history_payload {
    ($result_ref:expr, $arguments_ref:expr, $column:literal) => {
        concat!("SELECT COUNT(*) FROM workflow_runs r JOIN workflow_history_events h ON h.workflow_run_id=r.id WHERE ",
            $column, "<>$1 AND r.details_pruned_at IS NULL AND (((h.event_type IN ('SideEffectRecorded','ChildRunCompleted') OR (h.event_type='ActivityCompleted' AND r.run_number>1)) AND ",
            $result_ref, "=$2) OR (h.event_type='ChildWorkflowScheduled' AND ", $arguments_ref, "=$3))")
    };
}

macro_rules! history_payload_reference_queries {
    ($result_ref:expr, $arguments_ref:expr) => {
        [
            [
                history_payload_references!($result_ref, $arguments_ref, "r.id"),
                history_payload_references!($result_ref, $arguments_ref, "r.namespace"),
            ],
            [
                retained_history_payload!($result_ref, $arguments_ref, "r.id"),
                retained_history_payload!($result_ref, $arguments_ref, "r.namespace"),
            ],
        ]
    };
}

macro_rules! turn_input_through_sql {
    ($types:literal, $not:literal, $group_metadata:expr, $run:literal, $input_cut:literal, $turn_cut:literal) => {
        concat!("SELECT i.history_sequence FROM dw_workflow_turn_inputs i \
            JOIN workflow_history_events e ON e.workflow_run_id=i.workflow_run_id AND e.sequence=i.history_sequence ",
            "JOIN dw_workflow_turns t ON t.workflow_run_id=i.workflow_run_id AND t.turn_sequence=i.turn_sequence ",
            "WHERE i.workflow_run_id=", $run, " AND i.history_sequence<=", $input_cut,
            " AND t.history_start_sequence<=", $turn_cut,
            " AND e.event_type IN ", $types, " AND ", $not, "(", $group_metadata, ")")
    };
}

/// Server #1683: every replay-feature probe of a workflow-task claim's
/// eligibility as one statement, one 0/1 column per probe. Each `EXISTS`
/// holds its probe's own predicate (`replay_census::tests` checks they stay
/// the same text), so the census answers exactly what the probes would in
/// the same transaction. Placeholders are in order and used once.
macro_rules! replay_census_sql {
    // Each backend's JSON predicates, kept here beside the shape.
    (postgres) => {
        replay_census_sql!(
            "json_typeof(payload->'_server_workflow_turn_enrollment')='boolean' AND payload->>'_server_workflow_turn_enrollment'='true'",
            concat!("json_typeof(", json_with_nul!("payload"), "->'exception'->'causes')='array'"),
            concat!(json_with_nul!("activity_options"), "->>'execution_mode'='local' AND ", json_with_nul!("activity_options"), "->>'cancellation_policy' IS NOT NULL"),
            concat!(json_with_nul!("e.payload"), "->'parallel_group_id' IS NOT NULL OR ", json_with_nul!("e.payload"), "->'parallel_group_path'->0 IS NOT NULL"),
            "payload::text")
    };
    (sqlite) => {
        replay_census_sql!(
            "json_type(payload,'$._server_workflow_turn_enrollment')='true'",
            "json_type(payload,'$.exception.causes')='array'",
            "json_extract(activity_options,'$.execution_mode')='local' AND json_extract(activity_options,'$.cancellation_policy') IS NOT NULL",
            "json_type(e.payload,'$.parallel_group_id') IS NOT NULL OR json_type(e.payload,'$.parallel_group_path[0]') IS NOT NULL",
            "payload")
    };
    (mysql) => {
        replay_census_sql!(
            "JSON_TYPE(JSON_EXTRACT(payload,'$._server_workflow_turn_enrollment'))='BOOLEAN' AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$._server_workflow_turn_enrollment'))='true'",
            "JSON_TYPE(JSON_EXTRACT(payload,'$.exception.causes'))='ARRAY'",
            "JSON_UNQUOTE(JSON_EXTRACT(activity_options,'$.execution_mode'))='local' AND JSON_EXTRACT(activity_options,'$.cancellation_policy') IS NOT NULL",
            "JSON_EXTRACT(e.payload,'$.parallel_group_id') IS NOT NULL OR JSON_EXTRACT(e.payload,'$.parallel_group_path[0]') IS NOT NULL",
            "CAST(payload AS CHAR)")
    };
    ($tracking:literal, $cause:expr, $local_policy:expr, $group_metadata:expr, $started_text:literal) => {
        concat!(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM dw_workflow_turns WHERE workflow_run_id=$1 ",
            "UNION ALL SELECT 1 FROM workflow_tasks WHERE workflow_run_id=$2 AND task_type='workflow' AND ", $tracking,
            ") THEN 1 ELSE 0 END AS turn_tracking, ",
            "CASE WHEN EXISTS (", turn_input_through_sql!(
                "('ChildRunCompleted','ChildRunFailed','ChildRunCancelled','ChildRunTerminated')",
                "NOT ", $group_metadata, "$3", "$4", "$5"
            ), ") THEN 1 ELSE 0 END AS child_inputs, ",
            "CASE WHEN EXISTS (",
            "SELECT i.history_sequence FROM dw_workflow_turn_inputs i \
            JOIN workflow_history_events e ON e.workflow_run_id=i.workflow_run_id AND e.sequence=i.history_sequence \
            JOIN dw_workflow_turns t ON t.workflow_run_id=i.workflow_run_id AND t.turn_sequence=i.turn_sequence \
            WHERE i.workflow_run_id=$6 AND i.history_sequence<=$7 AND t.history_start_sequence<=$8 \
            AND e.event_type IN ('ServiceCallStarted','ServiceCallCompleted','ServiceCallFailed','ServiceCallCancelled','ExternalSignalDelivered','ExternalSignalFailed')",
            ") THEN 1 ELSE 0 END AS outcome_inputs, ",
            "CASE WHEN EXISTS (SELECT first_history_sequence FROM dw_group_input_requirements WHERE workflow_run_id=$9 AND first_history_sequence<=$10",
            " UNION ALL ", turn_input_through_sql!(
                "('ActivityCompleted','ActivityFailed','ActivityTimedOut','ChildRunCancelled')",
                "", $group_metadata, "$11", "$12", "$13"
            ), ") THEN 1 ELSE 0 END AS group_inputs, ",
            "CASE WHEN EXISTS (",
            "SELECT 1 FROM workflow_history_events WHERE workflow_run_id=$14 AND sequence<=$15 \
            AND event_type IN ('ActivityRetryScheduled','ActivityFailed') AND ", $cause,
            ") THEN 1 ELSE 0 END AS cause_chain, ",
            "CASE WHEN EXISTS (SELECT 1 FROM dw_sdk_behavior_flag_activations WHERE workflow_run_id=$16 AND history_sequence<=$17",
            ") THEN 1 ELSE 0 END AS activation, ",
            "CASE WHEN EXISTS (SELECT 1 FROM dw_staged_workflow_patch_markers WHERE workflow_run_id=$18 AND history_sequence<=$19",
            ") THEN 1 ELSE 0 END AS patch_markers, ",
            "CASE WHEN EXISTS (SELECT 1 FROM dw_workflow_turns WHERE workflow_run_id=$20 AND open_guard=1",
            ") THEN 1 ELSE 0 END AS open_turn, ",
            "CASE WHEN EXISTS (SELECT 1 FROM activity_executions WHERE workflow_run_id=$21 AND ", $local_policy,
            ") THEN 1 ELSE 0 END AS local_policies, ",
            // Not a probe: the run's start payload, which the claim's
            // definition routing reads next (`STARTED_PAYLOAD_SQL`), as text.
            "(SELECT ", $started_text, " FROM workflow_history_events WHERE workflow_run_id=$22 ",
            "AND event_type='WorkflowStarted' ORDER BY sequence LIMIT 1) AS started_payload"
        )
    };
}

macro_rules! replay_turn_input_sql {
    ($group_metadata:expr) => {
        // Match portable import's distinction between plain child outcomes and
        // group applications. Timer inputs use the scalar turn contract.
        const PLAIN_CHILD_TURN_INPUT_SQL: &str = concat!(turn_input_through_sql!(
            "('ChildRunCompleted','ChildRunFailed','ChildRunCancelled','ChildRunTerminated')",
            "NOT ", $group_metadata, "$1", "$2", "$3"
        ), " LIMIT 1");
        const GROUP_TURN_INPUT_SQL: &str = concat!(
            "SELECT first_history_sequence FROM dw_group_input_requirements WHERE workflow_run_id=$1 AND first_history_sequence<=$2",
            " UNION ALL ", turn_input_through_sql!(
            "('ActivityCompleted','ActivityFailed','ActivityTimedOut','ChildRunCancelled')",
            "", $group_metadata, "$3", "$4", "$5"
        ), " LIMIT 1");
        const GROUPED_SCHEDULE_SQL: &str = concat!(
            "SELECT e.sequence FROM workflow_history_events e WHERE e.workflow_run_id=$1 ",
            "AND e.event_type IN ('ActivityScheduled','ChildWorkflowScheduled') AND (",
            $group_metadata, ") LIMIT 1"
        );
    };
}

pub(super) trait Backend: Database {
    const PHP_CONNECTION: &str;
    type EncodedTime: for<'q> Encode<'q, Self> + Type<Self> + Send + Sync + 'static;
    type EncodedOptionalTime: for<'q> Encode<'q, Self> + Type<Self> + Send + Sync + 'static;
    type EncodedDocument: for<'q> Encode<'q, Self> + Type<Self> + Send + Sync + 'static;
    type EncodedInteger: for<'q> Encode<'q, Self> + Type<Self> + Send + Sync + 'static;
    type EncodedFloat: for<'q> Encode<'q, Self> + Type<Self> + Send + Sync + 'static;
    type EncodedFlag: for<'q> Encode<'q, Self> + Type<Self> + Send + Sync + 'static;
    const HISTORY_PAGE: &str;
    const WORKFLOW_TURN_SIGNAL_SQL: &str;
    // Multi-statement reads that must observe one committed state. SQLite's
    // deferred read transaction already keeps one WAL snapshot.
    const READ_SNAPSHOT_BEGIN: &str = "BEGIN";
    // A read whose correctness needs one fixed snapshot whatever the server's
    // configured isolation (Server #1057). SQLite and PostgreSQL's ordinary
    // snapshot already is one; MySQL overrides it.
    const REPEATABLE_READ_SNAPSHOT_BEGIN: &str = Self::READ_SNAPSHOT_BEGIN;
    const COMMIT_HANDOFF: bool = false;
    /// Whether `DW_MYSQL_GROUP_COMMIT` applies (Server #1683): MySQL and
    /// MariaDB only. PostgreSQL and SQLite ignore the switch.
    const GROUP_COMMIT: bool = false;
    /// How the run-summary projector begins its transaction when
    /// `DW_ASYNC_RUN_SUMMARY` applies (Server #1683), or `None` where the
    /// switch is ignored. READ COMMITTED reads the run without shared locks
    /// and sees each newer committed summary version. SQLite's projector
    /// would be a second writer, so it keeps the inline projection.
    const ASYNC_SUMMARY_BEGIN: Option<&'static str> = None;
    /// Whether a savepoint that is kept is released at once (Server #1683).
    /// PostgreSQL's savepoint is a subtransaction that lasts until released,
    /// and SQLite's statement costs no round trip. MySQL and MariaDB drop
    /// every savepoint at commit or rollback, `ROLLBACK TO SAVEPOINT` drops
    /// only the later ones, and a `SAVEPOINT` that reuses a name replaces the
    /// earlier one, so an unreleased savepoint changes no outcome there; the
    /// release would only be a round trip.
    const RELEASES_SAVEPOINTS: bool = true;
    /// Lift [`STATEMENT_REPLY_BOUND`] from a pool connection for one
    /// transaction whose statements have no server-side or batch bound
    /// (Server #1368). The next checkout restores it. PostgreSQL keeps it:
    /// `statement_timeout` ends every statement there within 30 s. MySQL
    /// drops it, so a healthy server is never cut off mid-delete.
    fn lift_statement_reply_bound(_connection: &mut Self::Connection) {}
    /// Server #1683: whether [`patch_column`](Self::patch_column) patches
    /// this backend's rows, so the run snapshot keeps a row across the
    /// transaction's own known writes instead of reading it again.
    const PATCHES_ROWS: bool = false;
    /// A copy of `row` whose `column` holds `value`, decoded as a fresh read
    /// of the written row decodes it. `None` when this backend cannot patch
    /// a row, or this row's column cannot hold the value.
    fn patch_column(_row: &Self::Row, _column: &str, _value: super::run_snapshot::ColumnValue<'_>) -> Option<Self::Row> {
        None
    }
    const HISTORY_SEQUENCE_MAX: i64 = i64::MAX;
    const HISTORY_ADVANCE_RETURNS_ROW: bool = true;
    const HISTORY_ADVANCE_SQL: &str = "UPDATE workflow_runs SET last_history_sequence=last_history_sequence+1 WHERE id=$1 AND last_history_sequence>=0 AND last_history_sequence<$2 RETURNING last_history_sequence";
    const HISTORY_BATCH_ADVANCE_SQL: &str = "UPDATE workflow_runs SET last_history_sequence=last_history_sequence+$1 WHERE id=$2 AND last_history_sequence>=0 AND last_history_sequence<=$3 RETURNING last_history_sequence";
    // A run's activity history in sequence order, read as a stream so one
    // event at a time is decoded (Server #1691), with each payload's stored
    // size for the listing page's 8 MiB budget. A payload over that budget
    // can fit no page; it is masked before the driver allocates it.
    const ACTIVITY_METADATA_SCAN: &str = "SELECT sequence,event_type,CASE WHEN CAST(octet_length(CAST(payload AS TEXT)) AS BIGINT)<=8388608 THEN payload ELSE NULL END AS payload,CAST(octet_length(CAST(payload AS TEXT)) AS BIGINT) AS payload_bytes,workflow_task_id,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ActivityScheduled','ActivityStarted','ActivityHeartbeatRecorded','ActivityRetryScheduled','ActivityCompleted','ActivityFailed','ActivityTimedOut','ActivityCancelled') ORDER BY sequence";
    // Waits whose stored position differs from their chronological ordinal
    // over every retained wait of the run, as Workflow #941's projector stores.
    const WAIT_POSITION_MOVES: &str = "WITH clocks AS (SELECT id,wait_id,position,opened_at,EXTRACT(EPOCH FROM opened_at) AS seconds FROM workflow_run_waits WHERE workflow_run_id=$1), ordinals AS (SELECT id,position,ROW_NUMBER() OVER (ORDER BY CASE WHEN opened_at IS NULL THEN 1 ELSE 0 END,ROUND((CASE WHEN seconds<0 THEN 2*FLOOR(seconds)-seconds ELSE seconds END)*1000),wait_id)-1 AS ordinal FROM clocks) SELECT id,ordinal FROM ordinals WHERE position IS DISTINCT FROM ordinal ORDER BY ordinal LIMIT 100";
    const SUMMARY_UPSERT_SQL: &str = super::terminal_summary::SUMMARY_UPSERT_SQL;
    const SUMMARY_HISTORY_SQL: &str = "SELECT id,sequence,event_type,CAST(payload AS TEXT) AS payload_json FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 ORDER BY sequence LIMIT 16";
    const OBSERVATION_FAILURE_EVENT: &str = concat!("SELECT id,sequence,event_type,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND ", json_with_nul!("payload"), "->>'failure_id'=$2 AND event_type IN ('ActivityFailed','ActivityTimedOut','ChildRunFailed','ChildRunCancelled','ChildRunTerminated','WorkflowFailed','WorkflowTimedOut','WorkflowCancelled','WorkflowTerminated','UpdateCompleted') ORDER BY sequence DESC LIMIT 1");
    // Opted-in open runs whose recorded work deadline (Server #1201) has
    // passed, without a cooperative request. `WorkflowStarted` holds the
    // deadlines as Carbon ISO-8601 UTC strings, which order as text; the
    // caller recomputes the exact deadline before entering cleanup.
    const TIMEOUT_CLEANUP_DUE: &str = concat!("SELECT r.id FROM workflow_runs r JOIN workflow_history_events e ON e.workflow_run_id=r.id AND e.event_type='WorkflowStarted' WHERE r.status IN ('pending','running','waiting') AND r.cancellation_request_command_id IS NULL AND (r.execution_deadline_at IS NOT NULL OR r.run_deadline_at IS NOT NULL) AND (", json_with_nul!("e.payload"), "->'timeout_cleanup'->'work_deadlines'->>'execution'<=$1 OR ", json_with_nul!("e.payload"), "->'timeout_cleanup'->'work_deadlines'->>'run'<=$2) ORDER BY r.id LIMIT $3");
    const OBSERVATION_ATTRIBUTES: &str = "SELECT \"key\" AS attribute_key,type,value_string,value_keyword,value_int,value_float,CASE WHEN value_bool IS NULL THEN NULL WHEN value_bool THEN 1 ELSE 0 END AS value_bool,value_datetime,value_keyword_list FROM workflow_search_attributes WHERE workflow_run_id=$1 AND workflow_instance_id=$2 AND \"key\" IN ($3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22) ORDER BY \"key\" LIMIT 20";
    const ACTIVITY_HEARTBEAT_CHECKPOINT_SQL: &str = concat!("SELECT payload FROM workflow_history_events \
        WHERE workflow_run_id=$1 AND event_type='ActivityHeartbeatRecorded' \
        AND json_typeof(", json_with_nul!("payload"), "->'activity_execution_id')='string' AND ", json_with_nul!("payload"), "->>'activity_execution_id'=$2 \
        AND ", json_with_nul!("payload"), " #>> '{progress,details}' IS NOT NULL ORDER BY sequence DESC LIMIT 1");
    const HISTORY_EXTERNAL_PAYLOAD_QUERIES: [[&str; 2]; 2] = history_payload_reference_queries!(
        concat!(json_with_nul!("h.payload"), "->'result'->'external_payload'->>'reference_id'"),
        concat!(json_with_nul!("h.payload"), "->'arguments'->'external_payload'->>'reference_id'")
    );
    const ACTIVITY_RESULT_EVENT_SQL: &str = concat!("SELECT id,sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ActivityScheduled','ActivityStarted','ActivityHeartbeatRecorded','ActivityRetryScheduled','ActivityCompleted','ActivityFailed','ActivityTimedOut','ActivityCancelled') AND (", json_with_nul!("payload"), "->>'activity_execution_id'=$2 OR ", json_with_nul!("payload"), "->'activity'->>'id'=$3) ORDER BY sequence DESC LIMIT 1");
    const EXTERNAL_PAYLOAD_BYTES: &str = "SELECT CAST(COALESCE(SUM(size_bytes),0) AS BIGINT) FROM runtime_external_payloads WHERE namespace=$1";
    const WORKER_REGISTRATION_SQL: &str = super::store::WORKER_REGISTRATION_SQL;
    const TASK_CANDIDATES_SQL: &str = super::store::TASK_CANDIDATES_SQL;
    const TASK_CANDIDATE_BIND_SETS: usize = 1;
    const FIRST_TASK_CANDIDATES_SQL: &str = super::store::FIRST_TASK_CANDIDATES_SQL;
    const ACTIVITY_TASK_CANDIDATES_SQL: &str = super::store::ACTIVITY_TASK_CANDIDATES_SQL;
    const FIRST_ACTIVITY_TASK_CANDIDATES_SQL: &str = super::store::FIRST_ACTIVITY_TASK_CANDIDATES_SQL;
    const POLL_WAKE_TASKS_SQL: &str = super::cross_kind_poll::TASKS_SQL;
    const POLL_RECEIPT_CLEANUP_SQL: &str = super::store::POLL_RECEIPT_CLEANUP_SQL;
    const TIMER_TASK_SQL: &str;
    const TIMER_SCHEDULE_SQL: &str = concat!("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='TimerScheduled' AND ", json_with_nul!("payload"), "->>'timer_id'=$2 ORDER BY sequence DESC LIMIT 1");
    const WORKFLOW_TURN_TIMER_SQL: &str = concat!("SELECT e.id,e.sequence,e.payload,i.turn_sequence FROM workflow_history_events e LEFT JOIN dw_workflow_turn_inputs i ON i.workflow_run_id=e.workflow_run_id AND i.history_sequence=e.sequence WHERE e.workflow_run_id=$1 AND e.event_type='TimerFired' AND ", json_with_nul!("e.payload"), "->>'timer_id'=$2 ORDER BY e.sequence LIMIT 2");
    /// Server #1477: a retained activity failure cause chain through a
    /// history sequence. Its readers must have registered the v1 reader.
    const FAILURE_CAUSE_READER_SQL: &str = concat!("SELECT 1 FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence<=$2 AND event_type IN ('ActivityRetryScheduled','ActivityFailed') AND json_typeof(", json_with_nul!("payload"), "->'exception'->'causes')='array' LIMIT 1");
    const WORKFLOW_TURN_TRACKING_SQL: &str = "SELECT 1 FROM dw_workflow_turns WHERE workflow_run_id=$1 UNION ALL SELECT 1 FROM workflow_tasks WHERE workflow_run_id=$2 AND task_type='workflow' AND json_typeof(payload->'_server_workflow_turn_enrollment')='boolean' AND payload->>'_server_workflow_turn_enrollment'='true' LIMIT 1";
    replay_turn_input_sql!(concat!(json_with_nul!("e.payload"), "->'parallel_group_id' IS NOT NULL OR ", json_with_nul!("e.payload"), "->'parallel_group_path'->0 IS NOT NULL"));
    /// Server #1683: the eligibility probes as one statement ([`replay_census_sql`]).
    const REPLAY_CENSUS_SQL: &str = replay_census_sql!(postgres);
    const FORGOTTEN_HOLDS_SQL: &str = forgotten_holds_sql!(concat!(super::report_columns::json_with_nul!("w.payload"), "->>'resume_source_kind'"));
    const CANCEL_TIMER_TASK_SQL: &str = "UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL WHERE workflow_run_id=$1 AND task_type='timer' AND status IN ('ready','leased') AND payload->>'timer_id'=$2";
    /// The history sequence of a signal's `SignalReceived` event.
    const SIGNAL_RECEIVED_SEQUENCE_SQL: &str = concat!("SELECT sequence FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='SignalReceived' AND ", json_with_nul!("payload"), "->>'signal_id'=$2 ORDER BY sequence LIMIT 1");
    /// .github#232: whether a run's history records an explicit group
    /// policy outside the three bound names (a worker's supported policies,
    /// padded with an impossible empty name). A member's opening carries its
    /// group's immutable policy, so the openings are enough.
    const UNSUPPORTED_GROUP_POLICY_HISTORY: &str = concat!("SELECT 1 FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ActivityScheduled','TimerScheduled','ChildWorkflowScheduled','ConditionWaitOpened') AND ", json_with_nul!("payload"), "->>'parallel_group_policy' IS NOT NULL AND ", json_with_nul!("payload"), "->>'parallel_group_policy' NOT IN ($2,$3,$4) LIMIT 1");
    /// The distinct explicit group policies a run's history records.
    const RECORDED_GROUP_POLICIES: &str = concat!("SELECT DISTINCT ", json_with_nul!("payload"), "->>'parallel_group_policy' AS policy FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ActivityScheduled','TimerScheduled','ChildWorkflowScheduled','ConditionWaitOpened') AND ", json_with_nul!("payload"), "->>'parallel_group_policy' IS NOT NULL");
    const PARALLEL_GROUP_HISTORY_SQL: &str = concat!("SELECT event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence<$2 AND ", json_with_nul!("payload"), "->'parallel_group_path'->0->>'parallel_group_id'=$3 ORDER BY sequence");
    const PARALLEL_GROUP_ORIGIN_SQL: &str = concat!("SELECT id,sequence,event_type,workflow_command_id,payload,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ChildCancellationRequested' AND ", json_with_nul!("payload"), "->>'root_request_id'=$2 ORDER BY sequence LIMIT 1");
    // PostgreSQL compares text case-sensitively.
    const RUN_COMMANDS_SQL: &str =
        super::store::run_commands_sql!(
        "substr(s.arguments,1,30)='dw-native-external-payload-v1:'",
        "substr(c.payload,1,30)='dw-native-external-payload-v1:'",
        "substr(c.payload,1,23)='dw-external-payload:v1:'"
    );
    const SELECTION_RESOLUTION_SQL: &str = concat!("SELECT id,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='SelectionResolved' AND ", json_with_nul!("payload"), "->>'selection_group_id'=$2 ORDER BY sequence LIMIT 1");
    // Frozen run command/task repair counters use each backend's actual width.
    const REPAIR_COUNTER_MAX: i64 = i32::MAX as i64;
    const ACTIVITY_OPEN_TASK_SQL: &str = "SELECT * FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='activity' AND status IN ('ready','leased') AND payload->>'activity_execution_id'=$2 ORDER BY id LIMIT 1";
    // Local activities in the namespace, as PHP's operator metrics count them.
    const LOCAL_ACTIVITY_EXECUTIONS: &str = concat!("SELECT status FROM activity_executions WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE namespace=$1) AND ", json_with_nul!("activity_options"), "->>'execution_mode'='local'");
    const LOCAL_ACTIVITY_ATTEMPTS: &str = concat!("SELECT p.status FROM activity_attempts p JOIN activity_executions a ON a.id=p.activity_execution_id WHERE p.workflow_run_id IN (SELECT id FROM workflow_runs WHERE namespace=$1) AND ", json_with_nul!("a.activity_options"), "->>'execution_mode'='local'");
    // `PreparedLocalActivityPolicy::canReplayRun`: the run's local activities
    // with an authored cancellation policy.
    const LOCAL_POLICY_EXECUTIONS: &str = concat!("SELECT COUNT(*) FROM activity_executions WHERE workflow_run_id=$1 AND ", json_with_nul!("activity_options"), "->>'execution_mode'='local' AND ", json_with_nul!("activity_options"), "->>'cancellation_policy' IS NOT NULL");
    const QUERY_CACHE_GET: &str =
        "SELECT value,expiration FROM dw_query_cache WHERE \"key\"=$1";
    const QUERY_CACHE_GET_PAIR: &str = "SELECT 0 AS cache_part,value,expiration FROM dw_query_cache WHERE \"key\"=$1 UNION ALL SELECT 1 AS cache_part,value,expiration FROM dw_query_cache WHERE \"key\"=$2";
    const QUERY_CACHE_INSERT: &str =
        "INSERT INTO dw_query_cache(\"key\",value,expiration) VALUES ($1,$2,$3)";
    const QUERY_CACHE_UPDATE: &str =
        "UPDATE dw_query_cache SET value=$1,expiration=$2 WHERE \"key\"=$3";
    const QUERY_CACHE_PUT: &str = "INSERT INTO dw_query_cache(\"key\",value,expiration) VALUES ($1,$2,$3) ON CONFLICT (\"key\") DO UPDATE SET value=excluded.value,expiration=excluded.expiration";
    // A workflow poll's binding and answer rows, upserted together. Each row
    // keeps its own key, value and expiration; only the round trip is shared.
    const QUERY_CACHE_PUT_PAIR: &str = "INSERT INTO dw_query_cache(\"key\",value,expiration) VALUES ($1,$2,$3),($4,$5,$6) ON CONFLICT (\"key\") DO UPDATE SET value=excluded.value,expiration=excluded.expiration";
    const QUERY_CACHE_DELETE: &str = "DELETE FROM dw_query_cache WHERE \"key\"=$1";
    const QUERY_CACHE_DELETE_EXPIRED: &str = "DELETE FROM dw_query_cache WHERE \"key\"=$1 AND expiration<=$2";
    // One primary-key page of the whole cache table.
    const QUERY_CACHE_PAGE: &str = "SELECT \"key\",value,expiration FROM dw_query_cache WHERE \"key\">$1 ORDER BY \"key\" LIMIT 64";
    // A bounded batch of expired per-request query poll rows.
    const ACTIVITY_RELEASE_EXPIRED: &str = "SELECT \"key\" FROM dw_query_cache WHERE \"key\" LIKE 'dw-native-activity-release:%' AND expiration<=$1 ORDER BY expiration,\"key\" LIMIT $2";
    const QUERY_POLL_EXPIRED: &str = "SELECT \"key\" FROM dw_query_cache WHERE \"key\" LIKE 'dw-native-query-poll:%' AND expiration<=$1 ORDER BY expiration,\"key\" LIMIT $2";
    const WORKFLOW_POLL_EXPIRED: &str = "SELECT \"key\" FROM dw_query_cache WHERE \"key\" LIKE 'dw-native-workflow-poll-v2:%' AND expiration<=$1 ORDER BY expiration,\"key\" LIMIT $2";
    /// Add a cache row, or lock the existing one with a no-op update, so
    /// transactions over one poll request ID run one at a time.
    /// A worker session's running activity attempts held by its owner,
    /// other than one task (`activeActivityCount`).
    const SESSION_RUNNING_ATTEMPTS: &str = concat!("SELECT t.payload FROM activity_attempts p JOIN activity_executions e ON e.id=p.activity_execution_id JOIN workflow_tasks t ON t.id=p.workflow_task_id WHERE t.namespace=$1 AND p.status='running' AND p.lease_expires_at>$2 AND p.lease_owner=$3 AND ", json_with_nul!("e.activity_options"), "->'worker_session'->>'session_id'=$4 AND p.workflow_task_id<>$5");
    const QUERY_CACHE_LOCK: &str = "INSERT INTO dw_query_cache(\"key\",value,expiration) VALUES ($1,$2,$3) ON CONFLICT (\"key\") DO UPDATE SET expiration=dw_query_cache.expiration";
    /// `WorkflowTaskKindSelector`: create the queue's cursor at
    /// `update_validation` if it is missing, and lock it.
    const TASK_KIND_CURSOR_LOCK: &str = "INSERT INTO workflow_task_poll_cursors(namespace,task_queue,next_task_kind,created_at,updated_at) VALUES ($1,$2,'update_validation',$3,$4) ON CONFLICT (namespace,task_queue) DO UPDATE SET next_task_kind=workflow_task_poll_cursors.next_task_kind";
    const MEMO_INITIAL_INSERT: &str = "INSERT INTO workflow_memos(workflow_run_id,workflow_instance_id,\"key\",value,upserted_at_sequence,inherited_from_parent,created_at,updated_at,portable_value,portable_value_sequence) VALUES ($1,$2,$3,$4,0,false,$5,$6,$7,0)";
    const MEMO_INHERIT_INSERT: &str = "INSERT INTO workflow_memos(workflow_run_id,workflow_instance_id,\"key\",value,upserted_at_sequence,inherited_from_parent,created_at,updated_at,portable_value,portable_value_sequence) VALUES ($1,$2,$3,$4,1,true,$5,$6,$7,1)";
    const MEMO_READ: &str = "SELECT \"key\",value,portable_value,portable_value_sequence,upserted_at_sequence FROM workflow_memos WHERE workflow_run_id=$1 ORDER BY \"key\",id LIMIT 101";
    const MEMO_UPSERT: &str = "INSERT INTO workflow_memos(workflow_run_id,workflow_instance_id,\"key\",value,upserted_at_sequence,inherited_from_parent,created_at,updated_at,portable_value,portable_value_sequence) VALUES ($1,$2,$3,$4,$5,false,$6,$7,$8,$9) ON CONFLICT(workflow_run_id,\"key\") DO UPDATE SET value=excluded.value,upserted_at_sequence=excluded.upserted_at_sequence,inherited_from_parent=false,updated_at=excluded.updated_at,portable_value=excluded.portable_value,portable_value_sequence=excluded.portable_value_sequence";
    const MEMO_DELETE: &str =
        "DELETE FROM workflow_memos WHERE workflow_run_id=$1 AND \"key\"=$2";
    const SEARCH_ATTRIBUTE_ROWS: &str = "SELECT \"key\" AS attribute_key,type,value_string,value_keyword,value_int,value_float,CASE WHEN value_bool IS NULL THEN NULL WHEN value_bool THEN 1 ELSE 0 END AS value_bool,value_datetime,value_keyword_list FROM workflow_search_attributes WHERE workflow_run_id=$1 ORDER BY \"key\" LIMIT 1001";
    const SEARCH_ATTRIBUTE_UPSERT: &str = "INSERT INTO workflow_search_attributes(workflow_run_id,workflow_instance_id,\"key\",type,value_string,value_keyword,value_keyword_list,value_int,value_float,value_bool,value_datetime,upserted_at_sequence,inherited_from_parent,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,false,$13,$14) ON CONFLICT(workflow_run_id,\"key\") DO UPDATE SET workflow_instance_id=excluded.workflow_instance_id,type=excluded.type,value_string=excluded.value_string,value_keyword=excluded.value_keyword,value_keyword_list=excluded.value_keyword_list,value_int=excluded.value_int,value_float=excluded.value_float,value_bool=excluded.value_bool,value_datetime=excluded.value_datetime,upserted_at_sequence=excluded.upserted_at_sequence,inherited_from_parent=false,updated_at=excluded.updated_at";
    const SEARCH_ATTRIBUTE_DELETE: &str = "DELETE FROM workflow_search_attributes WHERE workflow_run_id=$1 AND \"key\"=$2";
    const SEARCH_ATTRIBUTE_KEY_ROWS: &str = "SELECT a.workflow_run_id,a.\"key\" AS attribute_key,a.type,a.value_string,a.value_keyword,a.value_int,a.value_float,CASE WHEN a.value_bool IS NULL THEN NULL WHEN a.value_bool THEN 1 ELSE 0 END AS value_bool,a.value_datetime,a.value_keyword_list FROM workflow_search_attributes a JOIN workflow_runs r ON r.id=a.workflow_run_id WHERE r.namespace=$1 AND a.\"key\"=$2";
    const SEARCH_ATTRIBUTE_INHERIT: &str = "INSERT INTO workflow_search_attributes(workflow_run_id,workflow_instance_id,\"key\",type,value_string,value_keyword,value_keyword_list,value_int,value_float,value_bool,value_datetime,upserted_at_sequence,inherited_from_parent,created_at,updated_at) SELECT $1,$2,\"key\",type,value_string,value_keyword,value_keyword_list,value_int,value_float,value_bool,value_datetime,1,true,$3,$4 FROM workflow_search_attributes WHERE workflow_run_id=$5";
    /// A redrive successor keeps each source row as it is, its upsert
    /// sequence and inheritance included (`copyForRedrive`, server#980).
    const MEMO_REDRIVE_COPY: &str = memo_redrive_copy!("\"key\"");
    const SEARCH_ATTRIBUTE_REDRIVE_COPY: &str = search_attribute_redrive_copy!("\"key\"");
    // Durable workflow stream items; `offset` is a reserved word.
    const STREAM_ITEM_BY_KEY: &str = "SELECT \"offset\" FROM workflow_durable_stream_items WHERE stream_id=$1 AND idempotency_key=$2 LIMIT 1";
    const STREAM_ITEM_INSERT: &str = "INSERT INTO workflow_durable_stream_items(stream_id,namespace,workflow_run_id,stream_name,\"offset\",idempotency_key,origin,origin_reference,payload,payload_reference,payload_codec,item_type,content_type,emitted_at,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)";
    const STREAM_ITEMS_WINDOW: &str = "SELECT * FROM workflow_durable_stream_items WHERE stream_id=$1 AND \"offset\">=$2 ORDER BY \"offset\" LIMIT $3";
    const STREAM_SWEEP_BOUNDARY: &str = "SELECT \"offset\" FROM workflow_durable_stream_items WHERE stream_id=$1 ORDER BY \"offset\" LIMIT 1 OFFSET $2";
    const STREAM_SWEEP_THROUGH: &str = "DELETE FROM workflow_durable_stream_items WHERE stream_id=$1 AND \"offset\"<=$2";
    // Durable stream items, and streams, holding an external payload
    // reference, which native does not settle (Server #774). PostgreSQL
    // stores these payloads as `json`, matched through its text.
    const STREAM_ITEM_REFERENCES: &str = concat!("SELECT COUNT(*) FROM workflow_durable_stream_items WHERE stream_id=$1 AND (payload_reference IS NOT NULL OR ", super::retention::reference!("payload::text"), ")");
    const RUN_STREAM_REFERENCES: &str = concat!(
        "SELECT (SELECT COUNT(*) FROM workflow_durable_stream_items WHERE workflow_run_id=$1 AND (payload_reference IS NOT NULL OR ", super::retention::reference!("payload::text"), "))",
        "+(SELECT COUNT(*) FROM workflow_durable_streams WHERE workflow_run_id=$2 AND ", super::retention::reference!("metadata::text"), ")"
    );
    // The namespace's stream rows holding an external reference, which
    // native's namespace delete does not settle ($1-$3 bind the namespace).
    const NAMESPACE_STREAM_REFERENCES: &str = concat!(
        "SELECT (SELECT COUNT(*) FROM workflow_durable_stream_items WHERE namespace=$1 AND (payload_reference IS NOT NULL OR ", super::retention::reference!("payload::text"), "))",
        "+(SELECT COUNT(*) FROM workflow_durable_streams WHERE namespace=$2 AND ", super::retention::reference!("metadata::text"), ")",
        "+(SELECT COUNT(*) FROM workflow_inbound_stream_items WHERE namespace=$3 AND ", super::retention::reference!("payload_blob"), ")"
    );
    // `duplicateBridgeCommand`: the latest accepted command PHP recorded for
    // this adapter, action, key and target name ($6 names the target field),
    // filtered in the database as PHP's JSON-path query is. PHP's bridge
    // commands carry no identity: no request id for a signal, the raw key
    // ($8) for an update.
    const BRIDGE_COMMAND: &str = "SELECT workflow_run_id,resolved_workflow_run_id FROM workflow_commands WHERE workflow_instance_id=$1 AND command_type=$2 AND status='accepted' AND context->'server'->'metadata'->>'adapter'=$3 AND context->'server'->'metadata'->>'action'=$4 AND context->'server'->'metadata'->>'idempotency_key'=$5 AND context->'server'->'metadata'->>$6=$7 AND (request_id IS NULL OR request_id=$8) ORDER BY accepted_at DESC,command_sequence DESC LIMIT 1";
    // The online-backup hold (Server #949). Its decisions use the database's
    // clock, as PHP's `ExternalPayloadBackupHold` does, so every process
    // agrees on expiry. PostgreSQL keeps `owner` as a uuid.
    // `clock_timestamp()` advances within a transaction, unlike `now()`.
    const DATABASE_UTC_CLOCK: &str = "SELECT clock_timestamp() AT TIME ZONE 'UTC' AS database_time";
    const BACKUP_HOLD_ROW: &str = "SELECT owner::text AS owner,acquired_at,expires_at FROM runtime_external_payload_backup_hold WHERE id=1";
    const BACKUP_HOLD_SAVE: &str = "UPDATE runtime_external_payload_backup_hold SET owner=CAST($1 AS uuid),acquired_at=$2,expires_at=$3 WHERE id=1";
    fn statement(sql: &'static str) -> Cow<'static, str> {
        Cow::Borrowed(sql)
    }

    fn bind_time(time: DateTime<Utc>) -> Self::EncodedTime;
    fn optional_time(time: Option<DateTime<Utc>>) -> Self::EncodedOptionalTime;
    fn document(value: &Value) -> Self::EncodedDocument;
    fn optional_integer(value: Option<i64>) -> Self::EncodedInteger;
    fn optional_float_value(value: Option<f64>) -> Self::EncodedFloat;
    fn optional_flag(value: Option<bool>) -> Self::EncodedFlag;
    fn optional_document(value: &Value) -> Option<Self::EncodedDocument> {
        (!value.is_null()).then(|| Self::document(value))
    }
    fn string(row: &Self::Row, field: &str) -> Result<String>;
    fn optional_string(row: &Self::Row, field: &str) -> Result<Option<String>>;
    fn number(row: &Self::Row, field: &str) -> Result<i64>;
    fn optional_number(row: &Self::Row, field: &str) -> Result<Option<i64>>;
    fn optional_float(row: &Self::Row, field: &str) -> Result<Option<f64>>;
    fn affected(result: Self::QueryResult) -> u64;
    fn advanced_history_sequence(_result: &Self::QueryResult) -> Option<i64> { None }
    fn instant(row: &Self::Row, field: &str) -> Result<DateTime<Utc>>;
    fn optional_instant(row: &Self::Row, field: &str) -> Result<Option<DateTime<Utc>>>;
    fn document_row(row: &Self::Row, field: &str) -> Result<Value>;
    fn optional_document_row(row: &Self::Row, field: &str) -> Result<Option<Value>>;
    fn begin(pool: &Pool<Self>) -> impl Future<Output = Result<Transaction<'static, Self>>> + Send;
    /// [`begin`](Self::begin) on a connection the caller already holds
    /// (a budgeted background transition; Server #1355).
    fn begin_on(connection: &mut Self::Connection) -> impl Future<Output = Result<Transaction<'_, Self>>> + Send;
    /// A read-only snapshot (`READ_SNAPSHOT_BEGIN`) on a connection the caller
    /// already holds (Server #1355). Each backend begins it itself, so generic
    /// callers see only this trait's `Send` future.
    fn begin_read_on(connection: &mut Self::Connection) -> impl Future<Output = Result<Transaction<'_, Self>>> + Send;
    /// Read one repeatable snapshot on an already budgeted connection.
    fn begin_repeatable_read_on(connection: &mut Self::Connection) -> impl Future<Output = Result<Transaction<'_, Self>>> + Send {
        Self::begin_read_on(connection)
    }
    /// Non-blocking cluster-wide pass lock for due schedules (Server #2040).
    /// Held on the single connection that executes the pass so a 1-connection
    /// maintenance pool never deadlocks, and released automatically by the
    /// database if the node stops mid-pass.
    type SchedulePassGuard: Send;
    fn try_acquire_schedule_pass(
        connection: &mut Self::Connection,
    ) -> impl Future<Output = Result<Option<Self::SchedulePassGuard>>> + Send;
    fn release_schedule_pass(
        connection: &mut Self::Connection,
        guard: Self::SchedulePassGuard,
    ) -> impl Future<Output = Result<()>> + Send;
    fn history_ready(pool: &Pool<Self>) -> impl Future<Output = bool> + Send;
}

fn sqlite_instant(value: String) -> Result<DateTime<Utc>> {
    // PHP's Workflow models store UTC SQL timestamps, including microseconds.
    // Earlier native development data used UTC RFC3339. Keep both readable;
    // other shapes/offsets require explicit conversion before takeover. The
    // accepted date prefix must match the SQL ordering expression exactly.
    if let Ok(time) = DateTime::parse_from_rfc3339(&value)
        && time.offset().local_minus_utc() == 0
        && (value.ends_with('Z') || value.ends_with("+00:00"))
        && value.get(..19) == Some(time.format("%Y-%m-%dT%H:%M:%S").to_string().as_str())
    {
        return Ok(time.with_timezone(&Utc));
    }
    if let Ok(time) = NaiveDateTime::parse_from_str(&value, "%Y-%m-%d %H:%M:%S%.f")
        && value.get(..19) == Some(time.format("%Y-%m-%d %H:%M:%S").to_string().as_str())
    {
        return Ok(time.and_utc());
    }
    Err(super::refuse(
        axum::http::StatusCode::CONFLICT,
        "unsupported_stored_timestamp",
    ))
}

impl Backend for Sqlite {
    const HISTORY_ADVANCE_SQL: &str = "UPDATE workflow_runs SET last_history_sequence=last_history_sequence+1 WHERE id=$1 AND typeof(last_history_sequence)='integer' AND last_history_sequence>=0 AND last_history_sequence<$2 RETURNING last_history_sequence";
    const HISTORY_BATCH_ADVANCE_SQL: &str = "UPDATE workflow_runs SET last_history_sequence=last_history_sequence+$1 WHERE id=$2 AND typeof(last_history_sequence)='integer' AND last_history_sequence>=0 AND last_history_sequence<=$3 RETURNING last_history_sequence";
    type EncodedInteger = Option<i64>;
    type EncodedFloat = Option<f64>;
    type EncodedFlag = Option<bool>;
    fn optional_integer(value: Option<i64>) -> Option<i64> {
        value
    }
    fn optional_float_value(value: Option<f64>) -> Option<f64> {
        value
    }
    fn optional_flag(value: Option<bool>) -> Option<bool> {
        value
    }
    const ACTIVITY_METADATA_SCAN: &str = "SELECT sequence,event_type,CASE WHEN length(CAST(payload AS BLOB))<=8388608 THEN payload ELSE NULL END AS payload,length(CAST(payload AS BLOB)) AS payload_bytes,workflow_task_id,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ActivityScheduled','ActivityStarted','ActivityHeartbeatRecorded','ActivityRetryScheduled','ActivityCompleted','ActivityFailed','ActivityTimedOut','ActivityCancelled') ORDER BY sequence";
    const PHP_CONNECTION: &str = "sqlite";
    const DATABASE_UTC_CLOCK: &str = "SELECT strftime('%Y-%m-%d %H:%M:%f','now') AS database_time";
    const BACKUP_HOLD_ROW: &str = "SELECT owner,acquired_at,expires_at FROM runtime_external_payload_backup_hold WHERE id=1";
    const BACKUP_HOLD_SAVE: &str = "UPDATE runtime_external_payload_backup_hold SET owner=$1,acquired_at=$2,expires_at=$3 WHERE id=1";
    // Carbon's millisecond comparison rounds at half a millisecond. Parse only
    // whole UTC seconds with SQLite's clock functions and round integer
    // microseconds explicitly; SQLite's fractional-date rounding differs at ties.
    // Preserve Carbon's signed U.u decimal key for pre-epoch dates as well.
    const WAIT_POSITION_MOVES: &str = r#"
WITH utc_waits AS (
    SELECT id,wait_id,position,opened_at,
        replace(replace(replace(opened_at,'T',' '),'Z',''),'+00:00','') AS utc_opened
    FROM workflow_run_waits WHERE workflow_run_id=$1
), clocks AS (
    SELECT *,unixepoch(substr(utc_opened,1,19))*1000000
        +(CASE WHEN unixepoch(substr(utc_opened,1,19))<0 THEN -1 ELSE 1 END)
        *CAST(CASE WHEN substr(utc_opened,20,1)='.'
            THEN substr(substr(utc_opened,21)||'000000',1,6) ELSE '000000' END AS INTEGER) AS micros
    FROM utc_waits
), ordinals AS (
    SELECT id,position,ROW_NUMBER() OVER (ORDER BY CASE WHEN opened_at IS NULL THEN 1 ELSE 0 END,
        CASE WHEN micros<0 THEN (micros-500)/1000 ELSE (micros+500)/1000 END,wait_id)-1 AS ordinal
    FROM clocks
)
SELECT id,ordinal FROM ordinals WHERE position IS NOT ordinal ORDER BY ordinal LIMIT 100
"#;
    const OBSERVATION_FAILURE_EVENT: &str = "SELECT id,sequence,event_type,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND json_extract(payload,'$.failure_id') COLLATE BINARY=$2 AND event_type IN ('ActivityFailed','ActivityTimedOut','ChildRunFailed','ChildRunCancelled','ChildRunTerminated','WorkflowFailed','WorkflowTimedOut','WorkflowCancelled','WorkflowTerminated','UpdateCompleted') ORDER BY sequence DESC LIMIT 1";
    const TIMEOUT_CLEANUP_DUE: &str = "SELECT r.id FROM workflow_runs r JOIN workflow_history_events e ON e.workflow_run_id=r.id AND e.event_type='WorkflowStarted' WHERE r.status IN ('pending','running','waiting') AND r.cancellation_request_command_id IS NULL AND (r.execution_deadline_at IS NOT NULL OR r.run_deadline_at IS NOT NULL) AND (json_extract(e.payload,'$.timeout_cleanup.work_deadlines.execution')<=$1 OR json_extract(e.payload,'$.timeout_cleanup.work_deadlines.run')<=$2) ORDER BY r.id LIMIT $3";
    const ACTIVITY_HEARTBEAT_CHECKPOINT_SQL: &str = "SELECT payload FROM workflow_history_events \
        WHERE workflow_run_id=$1 AND event_type='ActivityHeartbeatRecorded' \
        AND json_type(payload,'$.activity_execution_id')='text' \
        AND json_extract(payload,'$.activity_execution_id') COLLATE BINARY=$2 \
        AND json_type(payload,'$.progress.details')<>'null' ORDER BY sequence DESC LIMIT 1";
    const HISTORY_EXTERNAL_PAYLOAD_QUERIES: [[&str; 2]; 2] = history_payload_reference_queries!(
        "json_extract(h.payload,'$.result.external_payload.reference_id') COLLATE BINARY",
        "json_extract(h.payload,'$.arguments.external_payload.reference_id') COLLATE BINARY"
    );
    const ACTIVITY_RESULT_EVENT_SQL: &str = "SELECT id,sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ActivityScheduled','ActivityStarted','ActivityHeartbeatRecorded','ActivityRetryScheduled','ActivityCompleted','ActivityFailed','ActivityTimedOut','ActivityCancelled') AND (json_extract(payload,'$.activity_execution_id') COLLATE BINARY=$2 OR json_extract(payload,'$.activity.id') COLLATE BINARY=$3) ORDER BY sequence DESC LIMIT 1";
    const SESSION_RUNNING_ATTEMPTS: &str = "SELECT t.payload FROM activity_attempts p JOIN activity_executions e ON e.id=p.activity_execution_id JOIN workflow_tasks t ON t.id=p.workflow_task_id WHERE t.namespace=$1 AND p.status='running' AND p.lease_expires_at>$2 AND p.lease_owner=$3 AND json_extract(e.activity_options,'$.worker_session.session_id')=$4 AND p.workflow_task_id<>$5";
    const POLL_WAKE_TASKS_SQL: &str = r#"
WITH utc_tasks AS (
    SELECT t.id,t.namespace,t.queue,t.workflow_run_id,t.task_type,t.status,t.available_at,
        replace(replace(replace(t.available_at,'T',' '),'Z',''),'+00:00','') AS available_utc,
        replace(replace(replace(t.lease_expires_at,'T',' '),'Z',''),'+00:00','') AS lease_utc
    FROM workflow_tasks t WHERE t.namespace=$1 AND t.queue=$2 AND t.task_type!=$3 AND t.task_type IN ('workflow','activity') AND t.status IN ('ready','leased')
), ordered_tasks AS (
    SELECT *,
        rtrim(rtrim(CASE WHEN length(available_utc)=19 THEN available_utc||'.0' ELSE available_utc END,'0'),'.') AS available_order,
        rtrim(rtrim(CASE WHEN length(lease_utc)=19 THEN lease_utc||'.0' ELSE lease_utc END,'0'),'.') AS lease_order
    FROM utc_tasks
)
SELECT t.id,t.namespace,t.queue FROM ordered_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id
WHERE (r.status IN ('pending','running','waiting') OR (r.status='cancelled' AND t.task_type='activity'))
    AND (t.status='ready' OR (t.status='leased' AND t.lease_order<=rtrim(rtrim($4,'0'),'.')))
    AND (t.available_at IS NULL OR t.available_order<=rtrim(rtrim($5,'0'),'.'))
ORDER BY t.available_order,t.id LIMIT 100
"#;
    const SELECTION_RESOLUTION_SQL: &str = "SELECT id,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='SelectionResolved' AND json_extract(payload,'$.selection_group_id')=$2 ORDER BY sequence LIMIT 1";
    const STREAM_ITEM_REFERENCES: &str = concat!("SELECT COUNT(*) FROM workflow_durable_stream_items WHERE stream_id=$1 AND (payload_reference IS NOT NULL OR ", super::retention::reference!("payload"), ")");
    const RUN_STREAM_REFERENCES: &str = concat!(
        "SELECT (SELECT COUNT(*) FROM workflow_durable_stream_items WHERE workflow_run_id=$1 AND (payload_reference IS NOT NULL OR ", super::retention::reference!("payload"), "))",
        "+(SELECT COUNT(*) FROM workflow_durable_streams WHERE workflow_run_id=$2 AND ", super::retention::reference!("metadata"), ")"
    );
    const NAMESPACE_STREAM_REFERENCES: &str = concat!(
        "SELECT (SELECT COUNT(*) FROM workflow_durable_stream_items WHERE namespace=$1 AND (payload_reference IS NOT NULL OR ", super::retention::reference!("payload"), "))",
        "+(SELECT COUNT(*) FROM workflow_durable_streams WHERE namespace=$2 AND ", super::retention::reference!("metadata"), ")",
        "+(SELECT COUNT(*) FROM workflow_inbound_stream_items WHERE namespace=$3 AND ", super::retention::reference!("payload_blob"), ")"
    );
    const BRIDGE_COMMAND: &str = "SELECT workflow_run_id,resolved_workflow_run_id FROM workflow_commands WHERE workflow_instance_id=$1 AND command_type=$2 AND status='accepted' AND json_extract(context,'$.server.metadata.adapter')=$3 AND json_extract(context,'$.server.metadata.action')=$4 AND json_extract(context,'$.server.metadata.idempotency_key')=$5 AND json_extract(context,'$.server.metadata.'||$6)=$7 AND (request_id IS NULL OR request_id=$8) ORDER BY accepted_at DESC,command_sequence DESC LIMIT 1";
    const REPAIR_COUNTER_MAX: i64 = i64::MAX;
    const ACTIVITY_OPEN_TASK_SQL: &str = "SELECT * FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='activity' AND status IN ('ready','leased') AND json_extract(payload,'$.activity_execution_id')=$2 ORDER BY id LIMIT 1";
    const LOCAL_ACTIVITY_EXECUTIONS: &str = "SELECT status FROM activity_executions WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE namespace=$1) AND json_extract(activity_options,'$.execution_mode')='local'";
    const LOCAL_ACTIVITY_ATTEMPTS: &str = "SELECT p.status FROM activity_attempts p JOIN activity_executions a ON a.id=p.activity_execution_id WHERE p.workflow_run_id IN (SELECT id FROM workflow_runs WHERE namespace=$1) AND json_extract(a.activity_options,'$.execution_mode')='local'";
    const LOCAL_POLICY_EXECUTIONS: &str = "SELECT COUNT(*) FROM activity_executions WHERE workflow_run_id=$1 AND json_extract(activity_options,'$.execution_mode')='local' AND json_extract(activity_options,'$.cancellation_policy') IS NOT NULL";
    type EncodedTime = String;
    type EncodedOptionalTime = Option<String>;
    type EncodedDocument = String;
    const TIMER_TASK_SQL: &str = "SELECT id,payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='timer' AND status='ready' AND json_extract(payload,'$.timer_id')=$2 AND namespace=$3";
    const TIMER_SCHEDULE_SQL: &str = "SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='TimerScheduled' AND json_extract(payload,'$.timer_id')=$2 ORDER BY sequence DESC LIMIT 1";
    const WORKFLOW_TURN_TIMER_SQL: &str = "SELECT e.id,e.sequence,e.payload,i.turn_sequence FROM workflow_history_events e LEFT JOIN dw_workflow_turn_inputs i ON i.workflow_run_id=e.workflow_run_id AND i.history_sequence=e.sequence WHERE e.workflow_run_id=$1 AND e.event_type='TimerFired' AND json_extract(e.payload,'$.timer_id')=$2 ORDER BY e.sequence LIMIT 2";
    const WORKFLOW_TURN_TRACKING_SQL: &str = "SELECT 1 FROM dw_workflow_turns WHERE workflow_run_id=$1 UNION ALL SELECT 1 FROM workflow_tasks WHERE workflow_run_id=$2 AND task_type='workflow' AND json_type(payload,'$._server_workflow_turn_enrollment')='true' LIMIT 1";
    const FAILURE_CAUSE_READER_SQL: &str = "SELECT 1 FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence<=$2 AND event_type IN ('ActivityRetryScheduled','ActivityFailed') AND json_type(payload,'$.exception.causes')='array' LIMIT 1";
    replay_turn_input_sql!("json_type(e.payload,'$.parallel_group_id') IS NOT NULL OR json_type(e.payload,'$.parallel_group_path[0]') IS NOT NULL");
    const REPLAY_CENSUS_SQL: &str = replay_census_sql!(sqlite);
    const FORGOTTEN_HOLDS_SQL: &str = forgotten_holds_sql!("json_extract(w.payload,'$.resume_source_kind')");
    const CANCEL_TIMER_TASK_SQL: &str = "UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL WHERE workflow_run_id=$1 AND task_type='timer' AND status IN ('ready','leased') AND json_extract(payload,'$.timer_id')=$2";
    const SIGNAL_RECEIVED_SEQUENCE_SQL: &str = "SELECT sequence FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='SignalReceived' AND json_extract(payload,'$.signal_id')=$2 ORDER BY sequence LIMIT 1";
    const UNSUPPORTED_GROUP_POLICY_HISTORY: &str = "SELECT 1 FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ActivityScheduled','TimerScheduled','ChildWorkflowScheduled','ConditionWaitOpened') AND json_extract(payload,'$.parallel_group_policy') IS NOT NULL AND json_extract(payload,'$.parallel_group_policy') NOT IN ($2,$3,$4) LIMIT 1";
    const RECORDED_GROUP_POLICIES: &str = "SELECT DISTINCT json_extract(payload,'$.parallel_group_policy') AS policy FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ActivityScheduled','TimerScheduled','ChildWorkflowScheduled','ConditionWaitOpened') AND json_extract(payload,'$.parallel_group_policy') IS NOT NULL";
    const PARALLEL_GROUP_HISTORY_SQL: &str = "SELECT event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence<$2 AND json_extract(payload,'$.parallel_group_path[0].parallel_group_id')=$3 ORDER BY sequence";
    const PARALLEL_GROUP_ORIGIN_SQL: &str = "SELECT id,sequence,event_type,workflow_command_id,payload,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ChildCancellationRequested' AND json_extract(payload,'$.root_request_id')=$2 ORDER BY sequence LIMIT 1";
    const RUN_COMMANDS_SQL: &str =
        super::store::run_commands_sql!(
        "substr(s.arguments,1,30) COLLATE BINARY='dw-native-external-payload-v1:'",
        "substr(c.payload,1,30) COLLATE BINARY='dw-native-external-payload-v1:'",
        "substr(c.payload,1,23) COLLATE BINARY='dw-external-payload:v1:'"
    );
    const WORKFLOW_TURN_SIGNAL_SQL: &str = "SELECT s.workflow_sequence FROM workflow_signal_records s WHERE s.workflow_run_id=$1 AND s.id=$2 AND s.workflow_sequence IS NOT NULL AND EXISTS (SELECT 1 FROM dw_workflow_turn_inputs i JOIN workflow_history_events e ON e.workflow_run_id=i.workflow_run_id AND e.sequence=i.history_sequence WHERE i.workflow_run_id=s.workflow_run_id AND i.history_sequence<=$3 AND i.turn_sequence<=$4 AND ((e.event_type='SignalApplied' AND e.workflow_command_id=s.workflow_command_id) OR (e.event_type='ConditionWaitSatisfied' AND json_extract(e.payload,'$.workflow_signal_id')=s.id)))";
    const HISTORY_PAGE: &str = "SELECT * FROM (SELECT *,SUM(length(CAST(payload AS BLOB))) OVER (ORDER BY sequence) AS page_bytes FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND sequence<=$3 ORDER BY sequence LIMIT $4) AS page WHERE page_bytes<=8388608 ORDER BY sequence";
    // Normalize only the two supported UTC storage shapes. Removing trailing
    // fractional zeros preserves exact decimal ordering, including earlier
    // native precision; SQLite's floating-point date functions are avoided.
    const TASK_CANDIDATES_SQL: &str = sqlite_task_candidates_sql!("100");
    const FIRST_TASK_CANDIDATES_SQL: &str = sqlite_task_candidates_sql!("10");
    const ACTIVITY_TASK_CANDIDATES_SQL: &str = sqlite_activity_task_candidates_sql!("100");
    const FIRST_ACTIVITY_TASK_CANDIDATES_SQL: &str = sqlite_activity_task_candidates_sql!("10");
    const POLL_RECEIPT_CLEANUP_SQL: &str = r#"
DELETE FROM dw_poll_receipts WHERE (namespace,worker_id,kind,request_id) IN (
    SELECT p.namespace,p.worker_id,p.kind,p.request_id
    FROM dw_poll_receipts p JOIN workflow_tasks t ON t.id=p.task_id
    WHERE rtrim(rtrim(CASE WHEN length(replace(replace(replace(p.expires_at,'T',' '),'Z',''),'+00:00',''))=19 THEN replace(replace(replace(p.expires_at,'T',' '),'Z',''),'+00:00','')||'.0' ELSE replace(replace(replace(p.expires_at,'T',' '),'Z',''),'+00:00','') END,'0'),'.')<=rtrim(rtrim($1,'0'),'.')
        AND (t.status!='leased' OR rtrim(rtrim(CASE WHEN length(replace(replace(replace(t.lease_expires_at,'T',' '),'Z',''),'+00:00',''))=19 THEN replace(replace(replace(t.lease_expires_at,'T',' '),'Z',''),'+00:00','')||'.0' ELSE replace(replace(replace(t.lease_expires_at,'T',' '),'Z',''),'+00:00','') END,'0'),'.')<=rtrim(rtrim($2,'0'),'.'))
    ORDER BY rtrim(rtrim(CASE WHEN length(replace(replace(replace(p.expires_at,'T',' '),'Z',''),'+00:00',''))=19 THEN replace(replace(replace(p.expires_at,'T',' '),'Z',''),'+00:00','')||'.0' ELSE replace(replace(replace(p.expires_at,'T',' '),'Z',''),'+00:00','') END,'0'),'.') LIMIT $3
)
"#;
    fn bind_time(time: DateTime<Utc>) -> String {
        time.format("%Y-%m-%d %H:%M:%S%.6f").to_string()
    }
    fn optional_time(time: Option<DateTime<Utc>>) -> Self::EncodedOptionalTime {
        time.map(Self::bind_time)
    }
    fn document(value: &Value) -> String {
        let document = value.to_string();
        #[cfg(debug_assertions)]
        super::capabilities_digest::debug_assert_unslotted(&document);
        document
    }
    fn string(row: &Self::Row, field: &str) -> Result<String> {
        Ok(row.try_get(field)?)
    }
    fn optional_string(row: &Self::Row, field: &str) -> Result<Option<String>> {
        Ok(row.try_get(field)?)
    }
    fn number(row: &Self::Row, field: &str) -> Result<i64> {
        Ok(row.try_get(field)?)
    }
    fn optional_number(row: &Self::Row, field: &str) -> Result<Option<i64>> {
        Ok(row.try_get(field)?)
    }
    fn optional_float(row: &Self::Row, field: &str) -> Result<Option<f64>> {
        Ok(row.try_get(field)?)
    }
    fn affected(result: Self::QueryResult) -> u64 {
        result.rows_affected()
    }
    fn instant(row: &Self::Row, field: &str) -> Result<DateTime<Utc>> {
        sqlite_instant(row.try_get(field)?)
    }
    fn optional_instant(row: &Self::Row, field: &str) -> Result<Option<DateTime<Utc>>> {
        row.try_get::<Option<String>, _>(field)?
            .map(sqlite_instant)
            .transpose()
    }
    fn document_row(row: &Self::Row, field: &str) -> Result<Value> {
        Ok(serde_json::from_str(&row.try_get::<String, _>(field)?)?)
    }
    fn optional_document_row(row: &Self::Row, field: &str) -> Result<Option<Value>> {
        match row.try_get::<Option<String>, _>(field)? {
            Some(value) => Ok(Some(serde_json::from_str(&value)?)),
            None => Ok(None),
        }
    }
    async fn begin(pool: &Pool<Self>) -> Result<Transaction<'static, Self>> {
        Ok(pool.begin_with("BEGIN IMMEDIATE").await?)
    }
    async fn begin_on(connection: &mut Self::Connection) -> Result<Transaction<'_, Self>> {
        Ok(sqlx::Connection::begin_with(connection, "BEGIN IMMEDIATE").await?)
    }
    async fn begin_read_on(connection: &mut Self::Connection) -> Result<Transaction<'_, Self>> {
        Ok(sqlx::Connection::begin_with(connection, Self::READ_SNAPSHOT_BEGIN).await?)
    }
    type SchedulePassGuard = Option<tokio::sync::OwnedMutexGuard<()>>;
    async fn try_acquire_schedule_pass(connection: &mut Self::Connection) -> Result<Option<Self::SchedulePassGuard>> {
        static FILE_LOCKS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>> =
            std::sync::OnceLock::new();
        let rows = sqlx::query("PRAGMA database_list").fetch_all(&mut *connection).await?;
        let file = rows
            .into_iter()
            .find(|row| row.try_get::<String, _>("name").is_ok_and(|name| name == "main"))
            .and_then(|row| row.try_get::<String, _>("file").ok())
            .unwrap_or_default();
        if file.is_empty() {
            return Ok(Some(None));
        }
        let mutex = {
            let mut locks = FILE_LOCKS
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            locks
                .entry(file)
                .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        Ok(mutex.try_lock_owned().ok().map(Some))
    }
    async fn release_schedule_pass(_connection: &mut Self::Connection, guard: Self::SchedulePassGuard) -> Result<()> {
        drop(guard);
        Ok(())
    }
    async fn history_ready(pool: &Pool<Self>) -> bool {
        let Ok(mut connection) = pool.acquire().await else {
            return false;
        };
        schema::verify_history(&mut connection).await.is_ok()
    }
}

// Published PHP document columns are json. SQLx's ordinary Json binding
// advertises jsonb, which rejects escaped NUL before conversion to json.
// Preserve the column contract while reusing SQLx's JSON wire encoder.
pub(super) struct PostgresDocument(Json<Value>);

impl Type<Postgres> for PostgresDocument {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        sqlx::postgres::PgTypeInfo::with_name("json")
    }
}

impl Encode<'_, Postgres> for PostgresDocument {
    fn encode_by_ref(
        &self,
        buffer: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> std::result::Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        <Json<Value> as Encode<'_, Postgres>>::encode_by_ref(&self.0, buffer)
    }
}

impl Backend for Postgres {
    const PATCHES_ROWS: bool = true;
    fn patch_column(row: &Self::Row, column: &str, value: super::run_snapshot::ColumnValue<'_>) -> Option<Self::Row> {
        use super::run_snapshot::ColumnValue;
        use sqlx::postgres::PgRowValue;
        // `timestamp` and `timestamptz` count microseconds from 2000-01-01.
        const POSTGRES_EPOCH_MICROS: i64 = 946_684_800_000_000;
        let value = match value {
            ColumnValue::Integer(number) => PgRowValue::Integer(number),
            ColumnValue::Text(Some(text)) => PgRowValue::Text(text),
            ColumnValue::Time(Some(time)) => PgRowValue::Timestamp(time.timestamp_micros().checked_sub(POSTGRES_EPOCH_MICROS)?),
            ColumnValue::Text(None) | ColumnValue::Time(None) => PgRowValue::Null,
        };
        row.with_value(column, value).ok()
    }
    const COMMIT_HANDOFF: bool = true;
    const ASYNC_SUMMARY_BEGIN: Option<&'static str> = Some("BEGIN ISOLATION LEVEL READ COMMITTED");
    const HISTORY_SEQUENCE_MAX: i64 = i32::MAX as i64;
    const TASK_CANDIDATES_SQL: &str = super::postgres::TASK_CANDIDATES_SQL;
    const FIRST_TASK_CANDIDATES_SQL: &str = super::postgres::FIRST_TASK_CANDIDATES_SQL;
    const ACTIVITY_TASK_CANDIDATES_SQL: &str = super::postgres::ACTIVITY_TASK_CANDIDATES_SQL;
    const FIRST_ACTIVITY_TASK_CANDIDATES_SQL: &str = super::postgres::FIRST_ACTIVITY_TASK_CANDIDATES_SQL;
    type EncodedInteger = Option<i64>;
    type EncodedFloat = Option<f64>;
    type EncodedFlag = Option<bool>;
    fn optional_integer(value: Option<i64>) -> Option<i64> {
        value
    }
    fn optional_float_value(value: Option<f64>) -> Option<f64> {
        value
    }
    fn optional_flag(value: Option<bool>) -> Option<bool> {
        value
    }
    const READ_SNAPSHOT_BEGIN: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";
    const PHP_CONNECTION: &str = "pgsql";
    fn optional_float(row: &Self::Row, field: &str) -> Result<Option<f64>> {
        Ok(row.try_get(field)?)
    }
    type EncodedTime = NaiveDateTime;
    type EncodedOptionalTime = Option<NaiveDateTime>;
    type EncodedDocument = PostgresDocument;
    const TIMER_TASK_SQL: &str = "SELECT id,payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='timer' AND status='ready' AND payload->>'timer_id'=$2 AND namespace=$3";
    const WORKFLOW_TURN_SIGNAL_SQL: &str = concat!("SELECT s.workflow_sequence FROM workflow_signal_records s WHERE s.workflow_run_id=$1 AND s.id=$2 AND s.workflow_sequence IS NOT NULL AND EXISTS (SELECT 1 FROM dw_workflow_turn_inputs i JOIN workflow_history_events e ON e.workflow_run_id=i.workflow_run_id AND e.sequence=i.history_sequence WHERE i.workflow_run_id=s.workflow_run_id AND i.history_sequence<=$3 AND i.turn_sequence<=$4 AND ((e.event_type='SignalApplied' AND e.workflow_command_id=s.workflow_command_id) OR (e.event_type='ConditionWaitSatisfied' AND ", json_with_nul!("e.payload"), "->>'workflow_signal_id'=s.id)))");
    const HISTORY_PAGE: &str = "SELECT * FROM (SELECT *,SUM(octet_length(payload::text)) OVER (ORDER BY sequence) AS page_bytes FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND sequence<=$3 ORDER BY sequence LIMIT $4) AS page WHERE page_bytes<=8388608 ORDER BY sequence";
    fn bind_time(time: DateTime<Utc>) -> NaiveDateTime {
        time.naive_utc()
    }
    fn optional_time(time: Option<DateTime<Utc>>) -> Self::EncodedOptionalTime {
        time.map(Self::bind_time)
    }
    fn document(value: &Value) -> PostgresDocument {
        #[cfg(debug_assertions)]
        super::capabilities_digest::debug_assert_unslotted(&value.to_string());
        PostgresDocument(Json(value.clone()))
    }
    fn string(row: &Self::Row, field: &str) -> Result<String> {
        Ok(row.try_get(field)?)
    }
    fn affected(result: Self::QueryResult) -> u64 {
        result.rows_affected()
    }
    fn optional_string(row: &Self::Row, field: &str) -> Result<Option<String>> {
        Ok(row.try_get(field)?)
    }
    fn number(row: &Self::Row, field: &str) -> Result<i64> {
        // PostgreSQL keeps PHP's smallint/integer/bigint physical columns.
        // Decode the actual width rather than changing the schema to fit Rust.
        if let Ok(number) = row.try_get::<i64, _>(field) {
            return Ok(number);
        }
        if let Ok(number) = row.try_get::<i32, _>(field) {
            return Ok(i64::from(number));
        }
        Ok(i64::from(row.try_get::<i16, _>(field)?))
    }
    fn optional_number(row: &Self::Row, field: &str) -> Result<Option<i64>> {
        if let Ok(number) = row.try_get::<Option<i64>, _>(field) {
            return Ok(number);
        }
        if let Ok(number) = row.try_get::<Option<i32>, _>(field) {
            return Ok(number.map(i64::from));
        }
        Ok(row.try_get::<Option<i16>, _>(field)?.map(i64::from))
    }
    fn instant(row: &Self::Row, field: &str) -> Result<DateTime<Utc>> {
        Ok(row.try_get::<NaiveDateTime, _>(field)?.and_utc())
    }
    fn optional_instant(row: &Self::Row, field: &str) -> Result<Option<DateTime<Utc>>> {
        Ok(row
            .try_get::<Option<NaiveDateTime>, _>(field)?
            .map(|time| time.and_utc()))
    }
    fn document_row(row: &Self::Row, field: &str) -> Result<Value> {
        Ok(row.try_get::<Json<Value>, _>(field)?.0)
    }
    fn optional_document_row(row: &Self::Row, field: &str) -> Result<Option<Value>> {
        Ok(row
            .try_get::<Option<Json<Value>>, _>(field)?
            .map(|value| value.0))
    }
    async fn begin(pool: &Pool<Self>) -> Result<Transaction<'static, Self>> {
        // The first single-namespace slice serializes its durable transitions
        // across independent pools/processes. Held long polls wait without it
        // (Store::task_poll_ready). Throughput/idle cost remain unqualified.
        Ok(pool.begin_with("BEGIN; SELECT pg_advisory_xact_lock(4924501473315676163)").await?)
    }
    async fn begin_on(connection: &mut Self::Connection) -> Result<Transaction<'_, Self>> {
        Ok(sqlx::Connection::begin_with(connection, "BEGIN; SELECT pg_advisory_xact_lock(4924501473315676163)").await?)
    }
    async fn begin_read_on(connection: &mut Self::Connection) -> Result<Transaction<'_, Self>> {
        Ok(sqlx::Connection::begin_with(connection, Self::READ_SNAPSHOT_BEGIN).await?)
    }
    type SchedulePassGuard = ();
    async fn try_acquire_schedule_pass(connection: &mut Self::Connection) -> Result<Option<Self::SchedulePassGuard>> {
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(4924501473315676164)")
            .fetch_one(connection)
            .await?;
        Ok(locked.then_some(()))
    }
    async fn release_schedule_pass(connection: &mut Self::Connection, _guard: Self::SchedulePassGuard) -> Result<()> {
        let _: bool = sqlx::query_scalar("SELECT pg_advisory_unlock(4924501473315676164)")
            .fetch_one(connection)
            .await?;
        Ok(())
    }
    async fn history_ready(pool: &Pool<Self>) -> bool {
        let Ok(mut connection) = pool.acquire().await else {
            return false;
        };
        postgres::verify_history(&mut connection).await.is_ok()
    }
}

// Equality on the dispatch index's status prefix preserves each range's
// order. The outer sort sees at most two bounded candidate pages. The
// same-run fence probe reads only the run's leased workflow tasks through
// dw_workflow_tasks_run_fence (Server #1327). MySQL 8.0 otherwise probes
// through the run index or the global status index.
macro_rules! mysql_status_candidates {
    ($status:literal, $namespace:literal, $queue:literal, $kind:literal, $lease_at:literal, $ready_at:literal, $build:literal, $fence_at:literal, $limit:literal) => {
        concat!("(SELECT t.*,r.workflow_type FROM workflow_tasks t FORCE INDEX (dw_workflow_tasks_scoped_dispatch) STRAIGHT_JOIN workflow_runs r FORCE INDEX (PRIMARY) ON r.id=t.workflow_run_id ",
            "WHERE t.namespace=", $namespace, " AND t.queue=", $queue, " AND t.task_type=", $kind, " AND t.status='", $status, "' ",
            "AND (r.status IN ('pending','running','waiting') OR (r.status='cancelled' AND t.task_type='activity')) ",
            "AND (t.status='ready' OR (t.task_type='workflow' AND t.lease_expires_at<=", $lease_at, ")) ",
            "AND (t.available_at IS NULL OR t.available_at<=", $ready_at, ") ",
            "AND (COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,'')) IS NULL OR COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,''))=", $build, ") ",
            "AND (t.task_type<>'workflow' OR NOT EXISTS (",
            "SELECT 1 FROM workflow_tasks o FORCE INDEX (dw_workflow_tasks_run_fence) WHERE o.workflow_run_id=t.workflow_run_id AND o.task_type='workflow' AND o.status='leased' AND o.id<>t.id ",
            "AND o.lease_expires_at>", $fence_at, ")) ",
            "ORDER BY t.priority,t.available_at,t.id LIMIT ", $limit, ")")
    };
}

macro_rules! mysql_task_candidates_sql {
    ($limit:literal) => {
        concat!("SELECT * FROM (", mysql_status_candidates!("ready", "$1", "$2", "$3", "$4", "$5", "$6", "$7", $limit),
            " UNION ALL ", mysql_status_candidates!("leased", "$8", "$9", "$10", "$11", "$12", "$13", "$14", $limit),
            ") AS candidates ORDER BY priority,available_at,id LIMIT ", $limit)
    };
}

macro_rules! mysql_activity_task_candidates_sql {
    ($limit:literal) => {
        concat!(
            "SELECT t.*,r.workflow_type FROM workflow_tasks t FORCE INDEX (dw_workflow_tasks_scoped_dispatch) STRAIGHT_JOIN workflow_runs r FORCE INDEX (PRIMARY) ON r.id=t.workflow_run_id ",
            "WHERE t.namespace=$1 AND t.queue=$2 AND t.task_type='activity' AND t.status='ready' ",
            "AND r.status IN ('pending','running','waiting','cancelled') ",
            "AND (t.available_at IS NULL OR t.available_at<=$3) ",
            "AND (COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,'')) IS NULL OR COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,''))=$4) ",
            "ORDER BY t.priority,t.available_at,t.id LIMIT ",
            $limit
        )
    };
}

impl Backend for MySql {
    fn lift_statement_reply_bound(connection: &mut Self::Connection) {
        connection.set_reply_timeout(None);
    }
    const PATCHES_ROWS: bool = true;
    fn patch_column(row: &Self::Row, column: &str, value: super::run_snapshot::ColumnValue<'_>) -> Option<Self::Row> {
        use super::run_snapshot::ColumnValue;
        use chrono::{Datelike, Timelike};
        use sqlx::mysql::MySqlRowValue;
        let value = match value {
            ColumnValue::Integer(number) => MySqlRowValue::Integer(number),
            ColumnValue::Text(Some(text)) => MySqlRowValue::Text(text),
            // Every session runs at `+00:00`, so a timestamp reads as UTC.
            ColumnValue::Time(Some(time)) => {
                let time = time.naive_utc();
                MySqlRowValue::DateTime {
                    year: u16::try_from(time.year()).ok()?, month: time.month() as u8, day: time.day() as u8,
                    hour: time.hour() as u8, minute: time.minute() as u8, second: time.second() as u8,
                    microsecond: Some(time.nanosecond() / 1000).filter(|micros| *micros < 1_000_000)?,
                }
            }
            ColumnValue::Text(None) | ColumnValue::Time(None) => MySqlRowValue::Null,
        };
        row.with_value(column, value).ok()
    }
    const COMMIT_HANDOFF: bool = true;
    const GROUP_COMMIT: bool = true;
    // One begin for the next transaction only: the session keeps its level.
    const ASYNC_SUMMARY_BEGIN: Option<&'static str> =
        Some("SET TRANSACTION ISOLATION LEVEL READ COMMITTED; START TRANSACTION");
    const RELEASES_SAVEPOINTS: bool = false;
    const HISTORY_SEQUENCE_MAX: i64 = u32::MAX as i64;
    const HISTORY_ADVANCE_RETURNS_ROW: bool = false;
    const HISTORY_ADVANCE_SQL: &str = "UPDATE workflow_runs SET last_history_sequence=LAST_INSERT_ID(last_history_sequence+1) WHERE id=$1 AND last_history_sequence>=0 AND last_history_sequence<$2";
    const HISTORY_BATCH_ADVANCE_SQL: &str = "UPDATE workflow_runs SET last_history_sequence=LAST_INSERT_ID(last_history_sequence+$1) WHERE id=$2 AND last_history_sequence>=0 AND last_history_sequence<=$3";
    fn advanced_history_sequence(result: &Self::QueryResult) -> Option<i64> {
        i64::try_from(result.last_insert_id()).ok()
    }
    const TASK_CANDIDATES_SQL: &str = mysql_task_candidates_sql!("100");
    const FIRST_TASK_CANDIDATES_SQL: &str = mysql_task_candidates_sql!("10");
    const ACTIVITY_TASK_CANDIDATES_SQL: &str = mysql_activity_task_candidates_sql!("100");
    const FIRST_ACTIVITY_TASK_CANDIDATES_SQL: &str = mysql_activity_task_candidates_sql!("10");
    const TASK_CANDIDATE_BIND_SETS: usize = 2;
    // The wake query can otherwise start from a run and range-check every
    // task in its queue, even with the explicit live-status predicate. Keep
    // the task status range first, then look up each candidate's run by PK.
    // All filters, ordering, limits and bound values use the common templates.
    const POLL_WAKE_TASKS_SQL: &str = super::cross_kind_poll::poll_wake_tasks_sql!("FROM workflow_tasks t FORCE INDEX (dw_workflow_tasks_poll) STRAIGHT_JOIN workflow_runs r");
    type EncodedInteger = Option<i64>;
    // MariaDB's Laravel driver may store the owner as its uuid type.
    const DATABASE_UTC_CLOCK: &str = "SELECT UTC_TIMESTAMP(6) AS database_time";
    const BACKUP_HOLD_ROW: &str = "SELECT CAST(owner AS CHAR(36)) AS owner,acquired_at,expires_at FROM runtime_external_payload_backup_hold WHERE id=1";
    const BACKUP_HOLD_SAVE: &str = "UPDATE runtime_external_payload_backup_hold SET owner=$1,acquired_at=$2,expires_at=$3 WHERE id=1";
    type EncodedFloat = Option<f64>;
    type EncodedFlag = Option<bool>;
    fn optional_integer(value: Option<i64>) -> Option<i64> {
        value
    }
    fn optional_float_value(value: Option<f64>) -> Option<f64> {
        value
    }
    fn optional_flag(value: Option<bool>) -> Option<bool> {
        value
    }
    const SEARCH_ATTRIBUTE_ROWS: &str = "SELECT `key` AS attribute_key,type,value_string,value_keyword,value_int,value_float,CASE WHEN value_bool IS NULL THEN NULL WHEN value_bool THEN 1 ELSE 0 END AS value_bool,value_datetime,value_keyword_list FROM workflow_search_attributes WHERE workflow_run_id=$1 ORDER BY `key` LIMIT 1001";
    const SEARCH_ATTRIBUTE_UPSERT: &str = "INSERT INTO workflow_search_attributes(workflow_run_id,workflow_instance_id,`key`,type,value_string,value_keyword,value_keyword_list,value_int,value_float,value_bool,value_datetime,upserted_at_sequence,inherited_from_parent,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,false,$13,$14) ON DUPLICATE KEY UPDATE workflow_instance_id=VALUES(workflow_instance_id),type=VALUES(type),value_string=VALUES(value_string),value_keyword=VALUES(value_keyword),value_keyword_list=VALUES(value_keyword_list),value_int=VALUES(value_int),value_float=VALUES(value_float),value_bool=VALUES(value_bool),value_datetime=VALUES(value_datetime),upserted_at_sequence=VALUES(upserted_at_sequence),inherited_from_parent=false,updated_at=VALUES(updated_at)";
    const SEARCH_ATTRIBUTE_DELETE: &str = "DELETE FROM workflow_search_attributes WHERE workflow_run_id=$1 AND `key`=$2";
    const SEARCH_ATTRIBUTE_KEY_ROWS: &str = "SELECT a.workflow_run_id,a.`key` AS attribute_key,a.type,a.value_string,a.value_keyword,a.value_int,a.value_float,CASE WHEN a.value_bool IS NULL THEN NULL WHEN a.value_bool THEN 1 ELSE 0 END AS value_bool,a.value_datetime,a.value_keyword_list FROM workflow_search_attributes a JOIN workflow_runs r ON r.id=a.workflow_run_id WHERE r.namespace=$1 AND a.`key`=$2";
    const SEARCH_ATTRIBUTE_INHERIT: &str = "INSERT INTO workflow_search_attributes(workflow_run_id,workflow_instance_id,`key`,type,value_string,value_keyword,value_keyword_list,value_int,value_float,value_bool,value_datetime,upserted_at_sequence,inherited_from_parent,created_at,updated_at) SELECT $1,$2,`key`,type,value_string,value_keyword,value_keyword_list,value_int,value_float,value_bool,value_datetime,1,true,$3,$4 FROM workflow_search_attributes WHERE workflow_run_id=$5";
    const STREAM_ITEM_BY_KEY: &str = "SELECT `offset` FROM workflow_durable_stream_items WHERE stream_id=$1 AND idempotency_key=$2 LIMIT 1";
    const STREAM_ITEM_INSERT: &str = "INSERT INTO workflow_durable_stream_items(stream_id,namespace,workflow_run_id,stream_name,`offset`,idempotency_key,origin,origin_reference,payload,payload_reference,payload_codec,item_type,content_type,emitted_at,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)";
    const STREAM_ITEMS_WINDOW: &str = "SELECT * FROM workflow_durable_stream_items WHERE stream_id=$1 AND `offset`>=$2 ORDER BY `offset` LIMIT $3";
    const STREAM_SWEEP_BOUNDARY: &str = "SELECT `offset` FROM workflow_durable_stream_items WHERE stream_id=$1 ORDER BY `offset` LIMIT 1 OFFSET $2";
    const STREAM_SWEEP_THROUGH: &str = "DELETE FROM workflow_durable_stream_items WHERE stream_id=$1 AND `offset`<=$2";
    const STREAM_ITEM_REFERENCES: &str = concat!("SELECT COUNT(*) FROM workflow_durable_stream_items WHERE stream_id=$1 AND (payload_reference IS NOT NULL OR ", super::retention::reference!("payload"), ")");
    const RUN_STREAM_REFERENCES: &str = concat!(
        "SELECT (SELECT COUNT(*) FROM workflow_durable_stream_items WHERE workflow_run_id=$1 AND (payload_reference IS NOT NULL OR ", super::retention::reference!("payload"), "))",
        "+(SELECT COUNT(*) FROM workflow_durable_streams WHERE workflow_run_id=$2 AND ", super::retention::reference!("metadata"), ")"
    );
    const NAMESPACE_STREAM_REFERENCES: &str = concat!(
        "SELECT (SELECT COUNT(*) FROM workflow_durable_stream_items WHERE namespace=$1 AND (payload_reference IS NOT NULL OR ", super::retention::reference!("payload"), "))",
        "+(SELECT COUNT(*) FROM workflow_durable_streams WHERE namespace=$2 AND ", super::retention::reference!("metadata"), ")",
        "+(SELECT COUNT(*) FROM workflow_inbound_stream_items WHERE namespace=$3 AND ", super::retention::reference!("payload_blob"), ")"
    );
    const READ_SNAPSHOT_BEGIN: &str = "START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY";
    // WITH CONSISTENT SNAPSHOT keeps the session's isolation and is ignored
    // outside REPEATABLE READ. SET TRANSACTION without SESSION or GLOBAL
    // applies to the next transaction only (MySQL and MariaDB), so this one
    // snapshot is fixed and the pooled session keeps its own level.
    const REPEATABLE_READ_SNAPSHOT_BEGIN: &str =
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY";
    // The run-and-sequence index keeps MySQL from sorting whole payload rows.
    const ACTIVITY_METADATA_SCAN: &str = "SELECT sequence,event_type,CASE WHEN CAST(octet_length(CAST(payload AS CHAR CHARACTER SET utf8mb4)) AS SIGNED)<=8388608 THEN payload ELSE NULL END AS payload,CAST(octet_length(CAST(payload AS CHAR CHARACTER SET utf8mb4)) AS SIGNED) AS payload_bytes,workflow_task_id,recorded_at FROM workflow_history_events FORCE INDEX (workflow_history_events_workflow_run_id_sequence_unique) WHERE workflow_run_id=$1 AND event_type IN ('ActivityScheduled','ActivityStarted','ActivityHeartbeatRecorded','ActivityRetryScheduled','ActivityCompleted','ActivityFailed','ActivityTimedOut','ActivityCancelled') ORDER BY sequence";
    const PHP_CONNECTION: &str = "mysql";
    const WAIT_POSITION_MOVES: &str = "WITH clocks AS (SELECT id,wait_id,position,opened_at,TIMESTAMPDIFF(MICROSECOND,'1970-01-01 00:00:00',opened_at) AS micros FROM workflow_run_waits WHERE workflow_run_id=?), ordinals AS (SELECT id,position,CAST(ROW_NUMBER() OVER (ORDER BY CASE WHEN opened_at IS NULL THEN 1 ELSE 0 END,ROUND((CASE WHEN micros<0 THEN 2*FLOOR(micros/1000000)*1000000-micros ELSE micros END)/1000),wait_id) AS SIGNED)-1 AS ordinal FROM clocks) SELECT id,ordinal FROM ordinals WHERE NOT (position <=> ordinal) ORDER BY ordinal LIMIT 100";
    // The run-and-sequence index keeps MySQL from sorting whole rows: a
    // filesort of one large payload exceeds the default sort buffer and
    // fails the transaction ("Out of sort memory").
    const SUMMARY_UPSERT_SQL: &str = super::terminal_summary::MYSQL_SUMMARY_UPSERT_SQL;
    const SUMMARY_HISTORY_SQL: &str = "SELECT id,sequence,event_type,CAST(payload AS CHAR) AS payload_json FROM workflow_history_events FORCE INDEX (workflow_history_events_workflow_run_id_sequence_unique) WHERE workflow_run_id=$1 AND sequence>$2 ORDER BY sequence LIMIT 16";
    const OBSERVATION_FAILURE_EVENT: &str = "SELECT id,sequence,event_type,recorded_at FROM workflow_history_events WHERE workflow_run_id=? AND CAST(JSON_UNQUOTE(JSON_EXTRACT(payload,'$.failure_id')) AS BINARY)=CAST(? AS BINARY) AND event_type IN ('ActivityFailed','ActivityTimedOut','ChildRunFailed','ChildRunCancelled','ChildRunTerminated','WorkflowFailed','WorkflowTimedOut','WorkflowCancelled','WorkflowTerminated','UpdateCompleted') ORDER BY sequence DESC LIMIT 1";
    // MySQL can otherwise start with a history scan and decode every
    // WorkflowStarted payload before eliminating runs without deadlines.
    const TIMEOUT_CLEANUP_DUE: &str =
        "SELECT r.id FROM workflow_runs r FORCE INDEX (dw_workflow_runs_status_deadline) \
         STRAIGHT_JOIN workflow_history_events e FORCE INDEX (workflow_history_events_workflow_run_id_sequence_unique) \
         ON e.workflow_run_id=r.id AND e.event_type='WorkflowStarted' \
         WHERE r.status IN ('pending','running','waiting') AND r.cancellation_request_command_id IS NULL \
         AND (r.execution_deadline_at IS NOT NULL OR r.run_deadline_at IS NOT NULL) \
         AND (CAST(JSON_UNQUOTE(JSON_EXTRACT(e.payload,'$.timeout_cleanup.work_deadlines.execution')) AS BINARY)<=CAST(? AS BINARY) \
         OR CAST(JSON_UNQUOTE(JSON_EXTRACT(e.payload,'$.timeout_cleanup.work_deadlines.run')) AS BINARY)<=CAST(? AS BINARY)) \
         ORDER BY r.id LIMIT ?";
    const OBSERVATION_ATTRIBUTES: &str = "SELECT `key` AS attribute_key,type,value_string,value_keyword,value_int,value_float,CASE WHEN value_bool IS NULL THEN NULL WHEN value_bool THEN 1 ELSE 0 END AS value_bool,value_datetime,value_keyword_list FROM workflow_search_attributes WHERE workflow_run_id=$1 AND workflow_instance_id=$2 AND `key` IN ($3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22) ORDER BY `key` LIMIT 20";
    fn optional_float(row: &Self::Row, field: &str) -> Result<Option<f64>> {
        Ok(row.try_get(field)?)
    }
    const ACTIVITY_HEARTBEAT_CHECKPOINT_SQL: &str = "SELECT payload FROM workflow_history_events \
        FORCE INDEX (workflow_history_events_workflow_run_id_sequence_unique) \
        WHERE workflow_run_id=$1 AND event_type='ActivityHeartbeatRecorded' \
        AND JSON_TYPE(JSON_EXTRACT(payload,'$.activity_execution_id'))='STRING' \
        AND CAST(JSON_UNQUOTE(JSON_EXTRACT(payload,'$.activity_execution_id')) AS BINARY)=CAST($2 AS BINARY) \
        AND JSON_TYPE(JSON_EXTRACT(payload,'$.progress.details'))<>'NULL' ORDER BY sequence DESC LIMIT 1";
    const HISTORY_EXTERNAL_PAYLOAD_QUERIES: [[&str; 2]; 2] = history_payload_reference_queries!(
        "CAST(JSON_UNQUOTE(JSON_EXTRACT(h.payload,'$.result.external_payload.reference_id')) AS BINARY)",
        "CAST(JSON_UNQUOTE(JSON_EXTRACT(h.payload,'$.arguments.external_payload.reference_id')) AS BINARY)"
    );
    const ACTIVITY_RESULT_EVENT_SQL: &str = "SELECT id,sequence,event_type,payload FROM workflow_history_events WHERE CAST(workflow_run_id AS BINARY)=CAST(? AS BINARY) AND event_type IN ('ActivityScheduled','ActivityStarted','ActivityHeartbeatRecorded','ActivityRetryScheduled','ActivityCompleted','ActivityFailed','ActivityTimedOut','ActivityCancelled') AND (CAST(JSON_UNQUOTE(JSON_EXTRACT(payload,'$.activity_execution_id')) AS BINARY)=CAST(? AS BINARY) OR CAST(JSON_UNQUOTE(JSON_EXTRACT(payload,'$.activity.id')) AS BINARY)=CAST(? AS BINARY)) ORDER BY sequence DESC LIMIT 1";
    const EXTERNAL_PAYLOAD_BYTES: &str = "SELECT CAST(COALESCE(SUM(size_bytes),0) AS SIGNED) FROM runtime_external_payloads WHERE namespace=$1";
    const MEMO_UPSERT: &str = "INSERT INTO workflow_memos(workflow_run_id,workflow_instance_id,`key`,value,upserted_at_sequence,inherited_from_parent,created_at,updated_at,portable_value,portable_value_sequence) VALUES ($1,$2,$3,$4,$5,false,$6,$7,$8,$9) ON DUPLICATE KEY UPDATE value=VALUES(value),upserted_at_sequence=VALUES(upserted_at_sequence),inherited_from_parent=false,updated_at=VALUES(updated_at),portable_value=VALUES(portable_value),portable_value_sequence=VALUES(portable_value_sequence)";
    const MEMO_DELETE: &str =
        "DELETE FROM workflow_memos WHERE workflow_run_id=$1 AND `key`=$2";
    const MEMO_INITIAL_INSERT: &str = "INSERT INTO workflow_memos(workflow_run_id,workflow_instance_id,`key`,value,upserted_at_sequence,inherited_from_parent,created_at,updated_at,portable_value,portable_value_sequence) VALUES ($1,$2,$3,$4,0,false,$5,$6,$7,0)";
    const MEMO_INHERIT_INSERT: &str = "INSERT INTO workflow_memos(workflow_run_id,workflow_instance_id,`key`,value,upserted_at_sequence,inherited_from_parent,created_at,updated_at,portable_value,portable_value_sequence) VALUES ($1,$2,$3,$4,1,true,$5,$6,$7,1)";
    const MEMO_READ: &str = "SELECT `key`,value,portable_value,portable_value_sequence,upserted_at_sequence FROM workflow_memos WHERE workflow_run_id=$1 ORDER BY `key`,id LIMIT 101";
    const SELECTION_RESOLUTION_SQL: &str = "SELECT id,payload FROM workflow_history_events WHERE workflow_run_id=? AND event_type='SelectionResolved' AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$.selection_group_id'))=? ORDER BY sequence LIMIT 1";
    const BRIDGE_COMMAND: &str = "SELECT workflow_run_id,resolved_workflow_run_id FROM workflow_commands WHERE workflow_instance_id=? AND command_type=? AND status='accepted' AND BINARY JSON_UNQUOTE(JSON_EXTRACT(context,'$.server.metadata.adapter'))=BINARY ? AND BINARY JSON_UNQUOTE(JSON_EXTRACT(context,'$.server.metadata.action'))=BINARY ? AND BINARY JSON_UNQUOTE(JSON_EXTRACT(context,'$.server.metadata.idempotency_key'))=BINARY ? AND BINARY JSON_UNQUOTE(JSON_EXTRACT(context,CONCAT('$.server.metadata.',?)))=BINARY ? AND (request_id IS NULL OR BINARY request_id=BINARY ?) ORDER BY accepted_at DESC,command_sequence DESC LIMIT 1";
    const REPAIR_COUNTER_MAX: i64 = u32::MAX as i64;
    const ACTIVITY_OPEN_TASK_SQL: &str = "SELECT * FROM workflow_tasks WHERE workflow_run_id=? AND task_type='activity' AND status IN ('ready','leased') AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$.activity_execution_id'))=? ORDER BY id LIMIT 1";
    const LOCAL_ACTIVITY_EXECUTIONS: &str = "SELECT status FROM activity_executions WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE namespace=?) AND JSON_UNQUOTE(JSON_EXTRACT(activity_options,'$.execution_mode'))='local'";
    const LOCAL_ACTIVITY_ATTEMPTS: &str = "SELECT p.status FROM activity_attempts p JOIN activity_executions a ON a.id=p.activity_execution_id WHERE p.workflow_run_id IN (SELECT id FROM workflow_runs WHERE namespace=?) AND JSON_UNQUOTE(JSON_EXTRACT(a.activity_options,'$.execution_mode'))='local'";
    const LOCAL_POLICY_EXECUTIONS: &str = "SELECT COUNT(*) FROM activity_executions WHERE workflow_run_id=? AND JSON_UNQUOTE(JSON_EXTRACT(activity_options,'$.execution_mode'))='local' AND JSON_EXTRACT(activity_options,'$.cancellation_policy') IS NOT NULL";
    type EncodedTime = DateTime<Utc>;
    type EncodedOptionalTime = Option<DateTime<Utc>>;
    type EncodedDocument = Json<Value>;
    const QUERY_CACHE_GET: &str =
        "SELECT value,expiration FROM dw_query_cache WHERE `key`=$1";
    const QUERY_CACHE_GET_PAIR: &str = "SELECT 0 AS cache_part,value,expiration FROM dw_query_cache WHERE `key`=$1 UNION ALL SELECT 1 AS cache_part,value,expiration FROM dw_query_cache WHERE `key`=$2";
    const QUERY_CACHE_INSERT: &str =
        "INSERT INTO dw_query_cache(`key`,value,expiration) VALUES ($1,$2,$3)";
    const QUERY_CACHE_UPDATE: &str =
        "UPDATE dw_query_cache SET value=$1,expiration=$2 WHERE `key`=$3";
    const QUERY_CACHE_PUT: &str = "INSERT INTO dw_query_cache(`key`,value,expiration) VALUES ($1,$2,$3) ON DUPLICATE KEY UPDATE value=VALUES(value),expiration=VALUES(expiration)";
    const QUERY_CACHE_PUT_PAIR: &str = "INSERT INTO dw_query_cache(`key`,value,expiration) VALUES ($1,$2,$3),($4,$5,$6) ON DUPLICATE KEY UPDATE value=VALUES(value),expiration=VALUES(expiration)";
    const QUERY_CACHE_DELETE: &str = "DELETE FROM dw_query_cache WHERE `key`=$1";
    const QUERY_CACHE_DELETE_EXPIRED: &str = "DELETE FROM dw_query_cache WHERE `key`=$1 AND expiration<=$2";
    const QUERY_CACHE_PAGE: &str = "SELECT `key`,value,expiration FROM dw_query_cache WHERE `key`>$1 ORDER BY `key` LIMIT 64";
    const ACTIVITY_RELEASE_EXPIRED: &str = "SELECT `key` FROM dw_query_cache WHERE `key` LIKE 'dw-native-activity-release:%' AND expiration<=$1 ORDER BY expiration,`key` LIMIT $2";
    const QUERY_POLL_EXPIRED: &str = "SELECT `key` FROM dw_query_cache WHERE `key` LIKE 'dw-native-query-poll:%' AND expiration<=$1 ORDER BY expiration,`key` LIMIT $2";
    const WORKFLOW_POLL_EXPIRED: &str = "SELECT `key` FROM dw_query_cache WHERE `key` LIKE 'dw-native-workflow-poll-v2:%' AND expiration<=$1 ORDER BY expiration,`key` LIMIT $2";
    const QUERY_CACHE_LOCK: &str = "INSERT INTO dw_query_cache(`key`,value,expiration) VALUES ($1,$2,$3) ON DUPLICATE KEY UPDATE expiration=expiration";
    const SESSION_RUNNING_ATTEMPTS: &str = "SELECT t.payload FROM activity_attempts p JOIN activity_executions e ON e.id=p.activity_execution_id JOIN workflow_tasks t ON t.id=p.workflow_task_id WHERE t.namespace=? AND p.status='running' AND p.lease_expires_at>? AND p.lease_owner=? AND JSON_UNQUOTE(JSON_EXTRACT(e.activity_options,'$.worker_session.session_id'))=? AND p.workflow_task_id<>?";
    const TASK_KIND_CURSOR_LOCK: &str = "INSERT INTO workflow_task_poll_cursors(namespace,task_queue,next_task_kind,created_at,updated_at) VALUES ($1,$2,'update_validation',$3,$4) ON DUPLICATE KEY UPDATE next_task_kind=next_task_kind";
    const TIMER_TASK_SQL: &str = "SELECT id,payload FROM workflow_tasks WHERE workflow_run_id=? AND task_type='timer' AND status='ready' AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$.timer_id'))=? AND BINARY namespace=BINARY ?";
    const TIMER_SCHEDULE_SQL: &str = "SELECT payload FROM workflow_history_events WHERE workflow_run_id=? AND event_type='TimerScheduled' AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$.timer_id'))=? ORDER BY sequence DESC LIMIT 1";
    const WORKFLOW_TURN_TIMER_SQL: &str = "SELECT e.id,e.sequence,e.payload,i.turn_sequence FROM workflow_history_events e LEFT JOIN dw_workflow_turn_inputs i ON i.workflow_run_id=e.workflow_run_id AND i.history_sequence=e.sequence WHERE e.workflow_run_id=? AND e.event_type='TimerFired' AND BINARY JSON_UNQUOTE(JSON_EXTRACT(e.payload,'$.timer_id'))=BINARY ? ORDER BY e.sequence LIMIT 2";
    const WORKFLOW_TURN_TRACKING_SQL: &str = "SELECT 1 FROM dw_workflow_turns WHERE workflow_run_id=? UNION ALL SELECT 1 FROM workflow_tasks WHERE workflow_run_id=? AND task_type='workflow' AND JSON_TYPE(JSON_EXTRACT(payload,'$._server_workflow_turn_enrollment'))='BOOLEAN' AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$._server_workflow_turn_enrollment'))='true' LIMIT 1";
    const FAILURE_CAUSE_READER_SQL: &str = "SELECT 1 FROM workflow_history_events WHERE workflow_run_id=? AND sequence<=? AND event_type IN ('ActivityRetryScheduled','ActivityFailed') AND JSON_TYPE(JSON_EXTRACT(payload,'$.exception.causes'))='ARRAY' LIMIT 1";
    replay_turn_input_sql!("JSON_EXTRACT(e.payload,'$.parallel_group_id') IS NOT NULL OR JSON_EXTRACT(e.payload,'$.parallel_group_path[0]') IS NOT NULL");
    // Ordered `$N` positions, converted by `statement`; its JSON paths
    // (`'$.'`) carry no digits and stay literal.
    const REPLAY_CENSUS_SQL: &str = replay_census_sql!(mysql);
    const FORGOTTEN_HOLDS_SQL: &str = forgotten_holds_sql!("JSON_UNQUOTE(JSON_EXTRACT(w.payload,'$.resume_source_kind'))");
    const CANCEL_TIMER_TASK_SQL: &str = "UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL WHERE workflow_run_id=? AND task_type='timer' AND status IN ('ready','leased') AND BINARY JSON_UNQUOTE(JSON_EXTRACT(payload,'$.timer_id'))=BINARY ?";
    const SIGNAL_RECEIVED_SEQUENCE_SQL: &str = "SELECT sequence FROM workflow_history_events WHERE workflow_run_id=? AND event_type='SignalReceived' AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$.signal_id'))=? ORDER BY sequence LIMIT 1";
    const UNSUPPORTED_GROUP_POLICY_HISTORY: &str = "SELECT 1 FROM workflow_history_events WHERE workflow_run_id=? AND event_type IN ('ActivityScheduled','TimerScheduled','ChildWorkflowScheduled','ConditionWaitOpened') AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$.parallel_group_policy')) IS NOT NULL AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$.parallel_group_policy')) NOT IN (?,?,?) LIMIT 1";
    const RECORDED_GROUP_POLICIES: &str = "SELECT DISTINCT JSON_UNQUOTE(JSON_EXTRACT(payload,'$.parallel_group_policy')) AS policy FROM workflow_history_events WHERE workflow_run_id=? AND event_type IN ('ActivityScheduled','TimerScheduled','ChildWorkflowScheduled','ConditionWaitOpened') AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$.parallel_group_policy')) IS NOT NULL";
    const PARALLEL_GROUP_HISTORY_SQL: &str = "SELECT event_type,payload FROM workflow_history_events WHERE workflow_run_id=? AND sequence<? AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$.parallel_group_path[0].parallel_group_id'))=? ORDER BY sequence";
    const PARALLEL_GROUP_ORIGIN_SQL: &str = "SELECT id,sequence,event_type,workflow_command_id,payload,recorded_at FROM workflow_history_events WHERE workflow_run_id=? AND event_type='ChildCancellationRequested' AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$.root_request_id'))=? ORDER BY sequence LIMIT 1";
    // The payload column's collation ignores case; compare bytes.
    const RUN_COMMANDS_SQL: &str =
        super::store::run_commands_sql!(
        "CAST(SUBSTRING(s.arguments,1,30) AS BINARY)='dw-native-external-payload-v1:'",
        "CAST(SUBSTRING(c.payload,1,30) AS BINARY)='dw-native-external-payload-v1:'",
        "CAST(SUBSTRING(c.payload,1,23) AS BINARY)='dw-external-payload:v1:'"
    );
    // First use the preserved run/sequence index to materialize only IDs and
    // byte counts for this bounded page. Sorting JSON payloads in the window
    // exhausts MySQL's default sort buffer before the size rejection can run.
    const WORKFLOW_TURN_SIGNAL_SQL: &str = "SELECT s.workflow_sequence FROM workflow_signal_records s WHERE s.workflow_run_id=? AND s.id=? AND s.workflow_sequence IS NOT NULL AND EXISTS (SELECT 1 FROM dw_workflow_turn_inputs i JOIN workflow_history_events e ON e.workflow_run_id=i.workflow_run_id AND e.sequence=i.history_sequence WHERE i.workflow_run_id=s.workflow_run_id AND i.history_sequence<=? AND i.turn_sequence<=? AND ((e.event_type='SignalApplied' AND e.workflow_command_id=s.workflow_command_id) OR (e.event_type='ConditionWaitSatisfied' AND JSON_UNQUOTE(JSON_EXTRACT(e.payload,'$.workflow_signal_id'))=s.id)))";
    const HISTORY_PAGE: &str = "SELECT h.* FROM (SELECT id,sequence,SUM(payload_bytes) OVER (ORDER BY sequence) AS page_bytes FROM (SELECT id,sequence,LENGTH(CAST(payload AS CHAR CHARACTER SET utf8mb4)) AS payload_bytes FROM workflow_history_events FORCE INDEX (workflow_history_events_workflow_run_id_sequence_unique) WHERE workflow_run_id=? AND sequence>? AND sequence<=? ORDER BY sequence LIMIT ?) AS sizes) AS page JOIN workflow_history_events h ON h.id=page.id WHERE page.page_bytes<=8388608 ORDER BY page.sequence";
    const WORKER_REGISTRATION_SQL: &str = "INSERT INTO workflow_worker_registrations(namespace,worker_id,task_queue,runtime,sdk_version,build_id,supported_workflow_types,supported_activity_types,capabilities,capability_manifest,last_heartbeat_at,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?) ON DUPLICATE KEY UPDATE task_queue=VALUES(task_queue),runtime=VALUES(runtime),sdk_version=VALUES(sdk_version),build_id=VALUES(build_id),supported_workflow_types=VALUES(supported_workflow_types),supported_activity_types=VALUES(supported_activity_types),capabilities=VALUES(capabilities),capability_manifest=VALUES(capability_manifest),last_heartbeat_at=VALUES(last_heartbeat_at),updated_at=VALUES(updated_at)";
    // MySQL quotes the reserved `key` column with backticks.
    const MEMO_REDRIVE_COPY: &str = memo_redrive_copy!("`key`");
    const SEARCH_ATTRIBUTE_REDRIVE_COPY: &str = search_attribute_redrive_copy!("`key`");
    fn statement(sql: &'static str) -> Cow<'static, str> {
        // These driver-owned templates already use '?' bindings and contain
        // literal '$.' JSON paths, not PostgreSQL bind placeholders.
        if !sql.contains('$')
            || sql == Self::TIMER_TASK_SQL
            || sql == Self::TIMER_SCHEDULE_SQL
            || sql == Self::WORKFLOW_TURN_TIMER_SQL
            || sql == Self::WORKFLOW_TURN_SIGNAL_SQL
            || sql == Self::WORKFLOW_TURN_TRACKING_SQL
            || sql == Self::FAILURE_CAUSE_READER_SQL
            || sql == Self::SIGNAL_RECEIVED_SEQUENCE_SQL
            || sql == Self::SELECTION_RESOLUTION_SQL
            || sql == Self::BRIDGE_COMMAND
            || sql == Self::ACTIVITY_OPEN_TASK_SQL
            || sql == Self::LOCAL_ACTIVITY_EXECUTIONS
            || sql == Self::LOCAL_ACTIVITY_ATTEMPTS
            || sql == Self::LOCAL_POLICY_EXECUTIONS
            || sql == Self::ACTIVITY_RESULT_EVENT_SQL
            || sql == Self::OBSERVATION_FAILURE_EVENT
            || sql == Self::SESSION_RUNNING_ATTEMPTS
        {
            return Cow::Borrowed(sql);
        }
        // Shared templates use ordered, unique $N positions. Convert only
        // compiled static SQL; request data never enters this string and stays
        // in SQLx bind parameters. The adapter accepts no arbitrary SQL input.
        // A '$' without digits, such as a JSON path '$[*]', stays literal.
        let mut parts = sql.split('$');
        let mut result = parts.next().unwrap().to_owned();
        let mut position = 0;
        for part in parts {
            let digits = part.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                result.push('$');
                result.push_str(part);
                continue;
            }
            position += 1;
            assert_eq!(
                part[..digits].parse::<usize>().ok(),
                Some(position),
                "native SQL templates require ordered unique positions"
            );
            result.push('?');
            result.push_str(&part[digits..]);
        }
        Cow::Owned(result)
    }
    fn bind_time(time: DateTime<Utc>) -> DateTime<Utc> {
        time
    }
    fn optional_time(time: Option<DateTime<Utc>>) -> Self::EncodedOptionalTime {
        time.map(Self::bind_time)
    }
    fn document(value: &Value) -> Json<Value> {
        #[cfg(debug_assertions)]
        super::capabilities_digest::debug_assert_unslotted(&value.to_string());
        Json(value.clone())
    }
    fn string(row: &Self::Row, field: &str) -> Result<String> {
        Ok(row.try_get(field)?)
    }
    fn optional_string(row: &Self::Row, field: &str) -> Result<Option<String>> {
        Ok(row.try_get(field)?)
    }
    fn number(row: &Self::Row, field: &str) -> Result<i64> {
        if let Ok(number) = row.try_get::<i64, _>(field) {
            return Ok(number);
        }
        i64::try_from(row.try_get::<u64, _>(field)?).map_err(|_| {
            super::refuse(
                axum::http::StatusCode::CONFLICT,
                "unsupported_stored_integer",
            )
        })
    }
    fn optional_number(row: &Self::Row, field: &str) -> Result<Option<i64>> {
        if let Ok(number) = row.try_get::<Option<i64>, _>(field) {
            return Ok(number);
        }
        row.try_get::<Option<u64>, _>(field)?
            .map(|number| {
                i64::try_from(number).map_err(|_| {
                    super::refuse(
                        axum::http::StatusCode::CONFLICT,
                        "unsupported_stored_integer",
                    )
                })
            })
            .transpose()
    }
    fn affected(result: Self::QueryResult) -> u64 {
        result.rows_affected()
    }
    fn instant(row: &Self::Row, field: &str) -> Result<DateTime<Utc>> {
        Ok(row.try_get(field)?)
    }
    fn optional_instant(row: &Self::Row, field: &str) -> Result<Option<DateTime<Utc>>> {
        Ok(row.try_get(field)?)
    }
    fn document_row(row: &Self::Row, field: &str) -> Result<Value> {
        Ok(row.try_get::<Json<Value>, _>(field)?.0)
    }
    fn optional_document_row(row: &Self::Row, field: &str) -> Result<Option<Value>> {
        Ok(row
            .try_get::<Option<Json<Value>>, _>(field)?
            .map(|value| value.0))
    }
    async fn begin(pool: &Pool<Self>) -> Result<Transaction<'static, Self>> {
        let mut tx = pool.begin().await?;
        mysql_ownership_lock(&mut tx).await?;
        Ok(tx)
    }
    async fn begin_on(connection: &mut Self::Connection) -> Result<Transaction<'_, Self>> {
        let mut tx = sqlx::Connection::begin(connection).await?;
        mysql_ownership_lock(&mut tx).await?;
        Ok(tx)
    }
    async fn begin_read_on(connection: &mut Self::Connection) -> Result<Transaction<'_, Self>> {
        Ok(sqlx::Connection::begin_with(connection, Self::READ_SNAPSHOT_BEGIN).await?)
    }
    async fn begin_repeatable_read_on(connection: &mut Self::Connection) -> Result<Transaction<'_, Self>> {
        Ok(sqlx::Connection::begin_with(connection, Self::REPEATABLE_READ_SNAPSHOT_BEGIN).await?)
    }
    type SchedulePassGuard = ();
    async fn try_acquire_schedule_pass(connection: &mut Self::Connection) -> Result<Option<Self::SchedulePassGuard>> {
        let locked: Option<i64> =
            sqlx::query_scalar("SELECT GET_LOCK(CONCAT('dw-native-schedules:',SHA1(DATABASE())),0)")
                .fetch_one(connection)
                .await?;
        Ok((locked == Some(1)).then_some(()))
    }
    async fn release_schedule_pass(connection: &mut Self::Connection, _guard: Self::SchedulePassGuard) -> Result<()> {
        let _: Option<i64> =
            sqlx::query_scalar("SELECT RELEASE_LOCK(CONCAT('dw-native-schedules:',SHA1(DATABASE())))")
                .fetch_one(connection)
                .await?;
        Ok(())
    }
    async fn history_ready(pool: &Pool<Self>) -> bool {
        let Ok(mut connection) = pool.acquire().await else {
            return false;
        };
        mysql::verify_history(&mut connection).await.is_ok()
    }
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;
    use chrono::SecondsFormat;
    use serde_json::json;

    /// Server #1057: the lock-free empty query poll needs one fixed snapshot.
    /// SQLite and PostgreSQL's ordinary snapshot is one; MySQL's is one only
    /// at REPEATABLE READ, so its begin sets that level for the next
    /// transaction alone, never the session or the server.
    #[test]
    fn repeatable_snapshot_begins_fix_one_snapshot_per_backend() {
        assert_eq!(<sqlx::Sqlite as Backend>::REPEATABLE_READ_SNAPSHOT_BEGIN, <sqlx::Sqlite as Backend>::READ_SNAPSHOT_BEGIN);
        assert_eq!(<sqlx::Postgres as Backend>::REPEATABLE_READ_SNAPSHOT_BEGIN, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY");
        let mysql = <sqlx::MySql as Backend>::REPEATABLE_READ_SNAPSHOT_BEGIN;
        assert_eq!(mysql, "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY");
        assert!(!mysql.contains("SESSION") && !mysql.contains("GLOBAL"));
        assert!(mysql.ends_with(<sqlx::MySql as Backend>::READ_SNAPSHOT_BEGIN));
    }

    #[test]
    fn mysql_statement_converts_numbered_positions_and_keeps_json_paths() {
        let sql = "SELECT COUNT(*) FROM s WHERE namespace=$1 AND at>=$2 AND t IN (SELECT jt.t FROM JSON_TABLE($3,'$[*]' COLUMNS(t VARCHAR(255) PATH '$')) jt)";
        assert_eq!(
            MySql::statement(sql),
            "SELECT COUNT(*) FROM s WHERE namespace=? AND at>=? AND t IN (SELECT jt.t FROM JSON_TABLE(?,'$[*]' COLUMNS(t VARCHAR(255) PATH '$')) jt)"
        );
    }

    #[test]
    fn mysql_accepts_the_server_1683_templates() {
        // Server #1683: the fold prefix check and the one-statement heartbeat
        // keep ordered unique positions, so MySQL can convert them.
        assert_eq!(MySql::statement(super::super::terminal_summary::FOLD_PREFIX_SQL).matches('?').count(), 2);
        assert_eq!(MySql::statement(super::super::worker_management::HEARTBEAT_SQL).matches('?').count(), 14);
    }

    #[test]
    #[should_panic(expected = "ordered unique positions")]
    fn mysql_statement_refuses_out_of_order_positions_after_a_json_path() {
        let _ = MySql::statement("SELECT '$[*]' WHERE a=$2");
    }

    #[test]
    fn mysql_status_candidate_template_keeps_positions_unique_across_both_ranges() {
        // Convert the actual production template. Reusing $1 in the second
        // range must fail the existing adapter assertion before any query.
        for sql in [MySql::TASK_CANDIDATES_SQL, MySql::FIRST_TASK_CANDIDATES_SQL] {
            let statement = MySql::statement(sql);
            assert_eq!(statement.matches('?').count(), 14);
        }
        for sql in [MySql::ACTIVITY_TASK_CANDIDATES_SQL, MySql::FIRST_ACTIVITY_TASK_CANDIDATES_SQL] {
            let statement = MySql::statement(sql);
            assert_eq!(statement.matches('?').count(), 4);
        }
        assert_eq!(MySql::TASK_CANDIDATE_BIND_SETS, 2);
    }

    #[tokio::test]
    async fn sqlite_activity_candidates_match_general_query_and_skip_leased_tasks() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = super::super::Runtime::open(
            directory.path().join("activity-candidates.sqlite").to_str().unwrap(),
            "test-token".into(),
        )
        .await
        .unwrap();
        let started = runtime
            .start(
                json!({"workflow_id":"activity-candidates","workflow_type":"echo","task_queue":"test","input":{"codec":"avro","blob":"wwHioz3/VYAiNwA="}}),
                None,
            )
            .await
            .unwrap();
        let run_id = started["run_id"].as_str().unwrap().to_owned();
        let pool = runtime.sqlite_pool();
        let clock = DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456Z")
            .unwrap()
            .with_timezone(&Utc);
        let past = Sqlite::bind_time(clock - chrono::Duration::seconds(10));
        let future = Sqlite::bind_time(clock + chrono::Duration::seconds(10));
        for (task_id, status, available_at, compat, priority) in [
            ("act-ready-0", "ready", Some(past.as_str()), None, 0_i64),
            ("act-ready-build", "ready", Some(past.as_str()), Some("v2"), 1_i64),
            ("act-future", "ready", Some(future.as_str()), None, 0_i64),
            ("act-leased", "leased", Some(past.as_str()), None, 0_i64),
        ] {
            sqlx::query(
                "INSERT INTO workflow_tasks(id,workflow_run_id,namespace,queue,task_type,status,priority,available_at,lease_expires_at,compatibility) VALUES ($1,$2,'default','test','activity',$3,$4,$5,$6,$7)",
            )
            .bind(task_id)
            .bind(&run_id)
            .bind(status)
            .bind(priority)
            .bind(available_at)
            .bind(if status == "leased" { Some(past.as_str()) } else { None })
            .bind(compat)
            .execute(pool)
            .await
            .unwrap();
        }
        for run_status in ["running", "cancelled", "completed"] {
            sqlx::query("UPDATE workflow_runs SET status=$1 WHERE id=$2")
                .bind(run_status)
                .bind(&run_id)
                .execute(pool)
                .await
                .unwrap();
            for build in [None, Some("v2"), Some("other")] {
                let general: Vec<String> = sqlx::query(Sqlite::TASK_CANDIDATES_SQL)
                    .bind("default")
                    .bind("test")
                    .bind("activity")
                    .bind(Sqlite::bind_time(clock))
                    .bind(Sqlite::bind_time(clock))
                    .bind(build)
                    .bind(Sqlite::bind_time(clock))
                    .fetch_all(pool)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|row| row.get::<String, _>("id"))
                    .collect();
                let specialized: Vec<String> = sqlx::query(Sqlite::ACTIVITY_TASK_CANDIDATES_SQL)
                    .bind("default")
                    .bind("test")
                    .bind(Sqlite::bind_time(clock))
                    .bind(build)
                    .fetch_all(pool)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|row| row.get::<String, _>("id"))
                    .collect();
                assert_eq!(specialized, general, "status={run_status} build={build:?}");
            }
        }
        runtime.close().await;
    }

    #[tokio::test]
    async fn sqlite_php_and_native_deadlines_keep_microsecond_claim_and_receipt_fences() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = super::super::Runtime::open(
            directory.path().join("time.sqlite").to_str().unwrap(),
            "test-token".into(),
        )
        .await
        .unwrap();
        runtime.start(json!({"workflow_id":"timestamp-fences", "workflow_type":"echo", "task_queue":"test", "input":{"codec":"avro","blob":"wwHioz3/VYAiNwA="}}), None).await.unwrap();
        let pool = runtime.sqlite_pool();
        let clock = DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456Z")
            .unwrap()
            .with_timezone(&Utc);
        // Values and decisions come from UTC deadline ordering. Execute the
        // actual compiled claim/cleanup queries with a fixed bound clock; no
        // float-based SQLite date conversion may round a microsecond fence.
        for (value, ready) in [
            ("2026-01-02 03:04:05.123455", true),
            ("2026-01-02 03:04:05.123456", true),
            ("2026-01-02 03:04:05.123457", false),
            ("2026-01-02T03:04:05.123455Z", true),
            ("2026-01-02T03:04:05.123456Z", true),
            ("2026-01-02T03:04:05.123457Z", false),
            ("2026-01-02T03:04:05.123456+00:00", true),
            ("2026-01-02T03:04:05.123457+00:00", false),
            ("2026-01-02T03:04:05.123Z", true),
            ("2026-01-02T03:04:05.124Z", false),
            ("2026-01-02 03:04:05", true),
            ("2026-01-02T03:04:06Z", false),
        ] {
            sqlx::query(
                "UPDATE workflow_tasks SET status='ready',available_at=$1,lease_expires_at=NULL",
            )
            .bind(value)
            .execute(pool)
            .await
            .unwrap();
            let available = sqlx::query(Sqlite::TASK_CANDIDATES_SQL)
                .bind("default")
                .bind("test")
                .bind("workflow")
                .bind(Sqlite::bind_time(clock))
                .bind(Sqlite::bind_time(clock))
                .bind(None::<&str>)
                .bind(Sqlite::bind_time(clock))
                .fetch_all(pool)
                .await
                .unwrap();
            assert_eq!(available.len(), usize::from(ready), "availability {value}");
            sqlx::query(
                "UPDATE workflow_tasks SET status='leased',available_at=NULL,lease_expires_at=$1",
            )
            .bind(value)
            .execute(pool)
            .await
            .unwrap();
            let expired = sqlx::query(Sqlite::TASK_CANDIDATES_SQL)
                .bind("default")
                .bind("test")
                .bind("workflow")
                .bind(Sqlite::bind_time(clock))
                .bind(Sqlite::bind_time(clock))
                .bind(None::<&str>)
                .bind(Sqlite::bind_time(clock))
                .fetch_all(pool)
                .await
                .unwrap();
            assert_eq!(expired.len(), usize::from(ready), "lease {value}");
            sqlx::query("INSERT INTO dw_poll_receipts(namespace,worker_id,kind,request_id,task_id,attempt,response,expires_at) SELECT 'default','worker','workflow','receipt',id,1,'{}',$1 FROM workflow_tasks")
                .bind(value).execute(pool).await.unwrap();
            sqlx::query(Sqlite::POLL_RECEIPT_CLEANUP_SQL)
                .bind(Sqlite::bind_time(clock))
                .bind(Sqlite::bind_time(clock))
                .bind(256_i64)
                .execute(pool)
                .await
                .unwrap();
            let retained: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_poll_receipts")
                .fetch_one(pool)
                .await
                .unwrap();
            assert_eq!(retained, i64::from(!ready), "receipt {value}");
            sqlx::query("DELETE FROM dw_poll_receipts")
                .execute(pool)
                .await
                .unwrap();
        }
        // Expiry and lease are independent fences. An old receipt for a live
        // lease stays bound; an expired lease does not erase a future receipt.
        for (expiry, lease, retained) in [
            (
                "2026-01-02 03:04:05.123455",
                "2026-01-02T03:04:05.123457Z",
                1,
            ),
            (
                "2026-01-02T03:04:05.123457Z",
                "2026-01-02 03:04:05.123455",
                1,
            ),
            (
                "2026-01-02T03:04:05.123456Z",
                "2026-01-02 03:04:05.123456",
                0,
            ),
        ] {
            sqlx::query("UPDATE workflow_tasks SET status='leased',lease_expires_at=$1")
                .bind(lease)
                .execute(pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO dw_poll_receipts(namespace,worker_id,kind,request_id,task_id,attempt,response,expires_at) SELECT 'default','worker','workflow','receipt',id,1,'{}',$1 FROM workflow_tasks")
                .bind(expiry).execute(pool).await.unwrap();
            sqlx::query(Sqlite::POLL_RECEIPT_CLEANUP_SQL)
                .bind(Sqlite::bind_time(clock))
                .bind(Sqlite::bind_time(clock))
                .bind(256_i64)
                .execute(pool)
                .await
                .unwrap();
            let actual: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_poll_receipts")
                .fetch_one(pool)
                .await
                .unwrap();
            assert_eq!(actual, retained, "expiry={expiry}, lease={lease}");
            sqlx::query("DELETE FROM dw_poll_receipts")
                .execute(pool)
                .await
                .unwrap();
        }
        runtime.close().await;
    }

    #[test]
    fn sqlite_timestamp_reads_preserve_php_microseconds_and_native_utc_instants() {
        for value in [
            "2026-01-02 03:04:05.123456",
            "2026-01-02T03:04:05.123456Z",
            "2026-01-02T03:04:05.123456+00:00",
        ] {
            let instant = sqlite_instant(value.into()).unwrap();
            assert_eq!(
                instant.to_rfc3339_opts(SecondsFormat::Micros, true),
                "2026-01-02T03:04:05.123456Z"
            );
        }
        for value in ["2026-01-02 03:04:05", "2026-01-02T03:04:05Z"] {
            assert_eq!(
                sqlite_instant(value.into())
                    .unwrap()
                    .timestamp_subsec_nanos(),
                0
            );
        }
        for value in [
            "not-a-date",
            "2026-02-30 03:04:05.123456",
            "2026-01-02 03:04:05.123456 trailing",
            "2026-01-02T03:04:05.123456+02:00",
            "2026-01-02T03:04:05.123456-02:00",
            "2026-01-02T03:04:05.123456-00:00",
            "2026-01-02t03:04:05.123456z",
            "2026-1-2 03:04:05.123456",
        ] {
            assert!(sqlite_instant(value.into()).is_err(), "invalid {value}");
        }
    }
}

/// InnoDB row locking releases on commit/rollback/process loss. This first
/// slice serializes transitions on its single ownership row.
async fn mysql_ownership_lock(tx: &mut Transaction<'_, MySql>) -> Result<()> {
    sqlx::query("SELECT engine FROM dw_server_schema WHERE engine='rust-development' AND version=? FOR UPDATE")
        .bind(schema_upgrade::VERSION).fetch_one(&mut **tx).await?;
    Ok(())
}

#[cfg(test)]
mod json_with_nul_tests {
    /// A PostgreSQL query that reads into an event, or into an activity's
    /// options with a late heartbeat, has to use `json_with_nul!`. Without it,
    /// one report with a NUL stops the query. A task's payload has none.
    #[test]
    fn every_query_that_can_meet_a_nul_is_guarded() {
        let mut guarded = 0;
        for file in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src/runtime")).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_none_or(|kind| kind != "rs") || path.to_string_lossy().ends_with("_tests.rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            for line in source.split("mod json_with_nul_tests").next().unwrap().lines() {
                guarded += line.matches("json_with_nul!(\"").count();
                let bare = ["payload", "activity_options"].iter().any(|column| ["->", " ->", "#>", " #>", "::jsonb", " AS jsonb"].iter()
                    .any(|read| line.contains(&format!("{column}{read}"))));
                let task = line.contains("workflow_tasks") || line.contains("_server_workflow_turn_enrollment") || line.contains("(t.payload->>");
                assert!(!bare || task, "{}: {line}", path.display());
            }
        }
        assert!(guarded > 25, "{guarded}");
    }
}

#[cfg(test)]
pub(super) async fn assert_schedule_pass_lock_serializes<DB: Backend>(pool_a: Pool<DB>, pool_b: Pool<DB>) {
    let mut conn_a = pool_a.acquire().await.unwrap();
    let mut conn_b = pool_b.acquire().await.unwrap();
    let guard = DB::try_acquire_schedule_pass(&mut conn_a)
        .await
        .unwrap()
        .expect("node A acquires schedule pass lock");
    assert!(
        DB::try_acquire_schedule_pass(&mut conn_b)
            .await
            .unwrap()
            .is_none(),
        "node B skips immediately while node A holds the lock"
    );
    // Closing conn_a without explicit release simulates a node stopping mid-pass.
    // The client returns once COM_QUIT/Terminate is flushed, so poll briefly
    // while the database server finishes tearing down the session and releases
    // its session-scoped lock.
    let _ = guard;
    conn_a.close().await.unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let guard_b = loop {
        if let Some(guard_b) = DB::try_acquire_schedule_pass(&mut conn_b).await.unwrap() {
            break guard_b;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "node B takes over once node A disconnects"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    DB::release_schedule_pass(&mut conn_b, guard_b)
        .await
        .unwrap();
}
