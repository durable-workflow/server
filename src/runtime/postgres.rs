//! PostgreSQL storage foundation. Existing PHP data is never adopted here.
//! HTTP execution and backup-first takeover remain separate qualification gates.
use std::{sync::OnceLock, time::Duration};

use axum::http::StatusCode;
use serde_json::Value;
use sqlx::{
    Connection, PgConnection, PgPool, SqlSafeStr,
    migrate::{Migration, MigrationType, Migrator},
    postgres::{PgConnectOptions, PgPoolOptions},
    types::Json,
};

use super::{Result, refuse};

pub const VERSION: i64 = 31;
pub const CATALOG_QUERY: &str = include_str!("postgres-catalog.sql");
type Catalog = Vec<(String, String, Json<Value>)>;

macro_rules! status_candidates {
    ($status:literal, $limit:literal) => {
        concat!("(SELECT t.*,r.workflow_type FROM workflow_tasks t ",
            "JOIN LATERAL (SELECT r.workflow_type FROM workflow_runs r ",
            "WHERE r.id=t.workflow_run_id AND (r.status IN ('pending','running','waiting') OR (r.status='cancelled' AND t.task_type='activity')) ",
            "AND (COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,'')) IS NULL OR COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,''))=$6) LIMIT 1) r ON true ",
            "WHERE t.namespace COLLATE \"C\"=$1 AND t.queue COLLATE \"C\"=$2 AND t.task_type COLLATE \"C\"=$3 AND t.status COLLATE \"C\"='", $status, "' ",
            "AND (t.status='ready' OR (t.task_type='workflow' AND t.lease_expires_at<=$4)) ",
            "AND (t.available_at IS NULL OR t.available_at<=$5) ",
            "AND (t.task_type<>'workflow' OR COALESCE(t.payload->>'resume_source_kind','')='workflow_update' OR NOT EXISTS (",
            "SELECT 1 FROM workflow_tasks o WHERE o.workflow_run_id=t.workflow_run_id AND o.task_type='workflow' AND o.status='leased' ",
            "AND o.id<>t.id AND o.lease_expires_at>$7 AND COALESCE(o.payload->>'resume_source_kind','')<>'workflow_update')) ",
            "ORDER BY t.priority,t.available_at,t.id LIMIT ", $limit, ")")
    };
}

macro_rules! postgres_task_candidates_sql {
    ($limit:literal) => {
        concat!("SELECT * FROM (", status_candidates!("ready", $limit),
            " UNION ALL ", status_candidates!("leased", $limit),
            ") AS candidates ORDER BY priority,available_at,id LIMIT ", $limit)
    };
}

// The disjoint ranges keep their first 100 fully filtered candidates. LATERAL
// keeps each fully filtered run lookup correlated, including before the tables
// have statistics. Keep compatibility under its LIMIT rather than estimating a
// second filter on the joined relation.
// Opaque scope keys use byte equality, matching the retained deterministic
// default collation, through the dedicated C-collated index. Their collation
// does not change the priority/availability/id ordering.
pub(super) const TASK_CANDIDATES_SQL: &str = postgres_task_candidates_sql!("100");
pub(super) const FIRST_TASK_CANDIDATES_SQL: &str = postgres_task_candidates_sql!("10");

fn migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v30_migrator().iter().next().expect("retained PostgreSQL migration");
        let step = step(previous.version).expect("run summary outbox step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and the run summary outbox", previous.description);
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            VERSION, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )]);
        migrations.set_locking(false);
        migrations
    })
}

fn retained_v30_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v29_migrator().iter().next().expect("retained PostgreSQL migration");
        let step = step(previous.version).expect("Waterline sessions step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and Waterline sessions", previous.description);
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            30, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )]);
        migrations.set_locking(false);
        migrations
    })
}

fn retained_v29_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v28_migrator().iter().next().expect("retained PostgreSQL migration");
        let step = step(previous.version).expect("namespace workflow deadline limits step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and namespace workflow deadline limits", previous.description);
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            29, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )]);
        migrations.set_locking(false);
        migrations
    })
}

fn retained_v28_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v27_migrator().iter().next().expect("retained PostgreSQL migration");
        let step = step(previous.version).expect("wide workflow deadline duration step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and wide workflow deadline durations", previous.description);
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            28, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )]);
        migrations.set_locking(false);
        migrations
    })
}

fn retained_v27_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v26_migrator().iter().next().expect("retained PostgreSQL migration");
        let step = step(previous.version).expect("SDK behavior flag activation lookup step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and SDK behavior flag activations", previous.description);
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            27, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )]);
        migrations.set_locking(false);
        migrations
    })
}

fn retained_v26_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v25_migrator().iter().next().expect("retained PostgreSQL migration");
        let step = step(previous.version).expect("group input requirements step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and grouped input requirements", previous.description);
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            26, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )]);
        migrations.set_locking(false);
        migrations
    })
}

fn retained_v25_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v24_migrator().iter().next().expect("retained PostgreSQL migration");
        let step = step(previous.version).expect("command trace parents step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and private command trace parents", previous.description);
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            25, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )]);
        migrations.set_locking(false);
        migrations
    })
}

fn retained_v24_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v23_migrator().iter().next().expect("released PostgreSQL migration");
        let step = step(previous.version).expect("run trace origins step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and private run trace origins", previous.description);
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            24, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )]);
        migrations.set_locking(false);
        migrations
    })
}

fn retained_v23_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v22_migrator().iter().next().expect("released PostgreSQL migration");
        let step = step(previous.version).expect("workflow turns step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and workflow turns", previous.description);
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            23, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )]);
        migrations.set_locking(false);
        migrations
    })
}

fn retained_v22_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v21_migrator().iter().next().expect("released PostgreSQL migration");
        let step = step(previous.version).expect("namespace activity defaults step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and namespace activity defaults", previous.description);
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            22, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )]);
        // The caller's transaction-scoped PostgreSQL advisory lock covers
        // the pre-migration recheck, ledger, DDL and marker together.
        migrations.set_locking(false);
        migrations
    })
}

// Preserve the released schema-21 bootstrap byte for byte.
fn retained_v21_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            21,
            "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and scoped dispatch index and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings and child supervisions across continue-as-new and maintenance scan indexes and workflow task lease loss and child summary checkpoints and same-run fence index".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql"),
                "\n",
                include_str!("../../migrations/postgres/0012_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/postgres/0013_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/postgres/0014_command_intents.sql"), "\n", include_str!("../../migrations/postgres/0015_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/postgres/0016_external_storage_bindings.sql"), "\n", include_str!("../../migrations/postgres/0017_child_supervisions.sql"), "\n", include_str!("../../migrations/postgres/0018_maintenance_scan_indexes.sql"), "\n", include_str!("../../migrations/postgres/0019_workflow_task_lease_loss.sql"), "\n", include_str!("../../migrations/postgres/0020_child_summary_checkpoints.sql"), "\n", include_str!("../../migrations/postgres/0021_same_run_fence_index.sql")
            )
            .into_sql_str(),
            false,
        )]);
        // The caller's transaction-scoped PostgreSQL advisory lock covers
        // the pre-migration recheck, ledger, DDL and marker together.
        migrations.set_locking(false);
        migrations
    })
}

// Keep the released PostgreSQL migration checksum for schema 20 (3.29.0).
fn retained_v20_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            20,
            "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and scoped dispatch index and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings and child supervisions across continue-as-new and maintenance scan indexes and workflow task lease loss and child summary checkpoints".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql"),
                "\n",
                include_str!("../../migrations/postgres/0012_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/postgres/0013_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/postgres/0014_command_intents.sql"), "\n", include_str!("../../migrations/postgres/0015_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/postgres/0016_external_storage_bindings.sql"), "\n", include_str!("../../migrations/postgres/0017_child_supervisions.sql"), "\n", include_str!("../../migrations/postgres/0018_maintenance_scan_indexes.sql"), "\n", include_str!("../../migrations/postgres/0019_workflow_task_lease_loss.sql"), "\n", include_str!("../../migrations/postgres/0020_child_summary_checkpoints.sql")
            )
            .into_sql_str(),
            false,
        )]);
        // The caller's transaction-scoped PostgreSQL advisory lock covers
        // the pre-migration recheck, ledger, DDL and marker together.
        migrations.set_locking(false);
        migrations
    })
}

// Keep the released PostgreSQL migration checksum for schema 19.
fn retained_v19_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            19,
            "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and scoped dispatch index and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings and child supervisions across continue-as-new and maintenance scan indexes and workflow task lease loss".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql"),
                "\n",
                include_str!("../../migrations/postgres/0012_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/postgres/0013_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/postgres/0014_command_intents.sql"), "\n", include_str!("../../migrations/postgres/0015_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/postgres/0016_external_storage_bindings.sql"), "\n", include_str!("../../migrations/postgres/0017_child_supervisions.sql"), "\n", include_str!("../../migrations/postgres/0018_maintenance_scan_indexes.sql"), "\n", include_str!("../../migrations/postgres/0019_workflow_task_lease_loss.sql")
            )
            .into_sql_str(),
            false,
        )]);
        // The caller's transaction-scoped PostgreSQL advisory lock covers
        // the pre-migration recheck, ledger, DDL and marker together.
        migrations.set_locking(false);
        migrations
    })
}

// Retain the released bootstrap for the schema immediately before lease loss tracking.
fn retained_v18_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            18,
            "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and scoped dispatch index and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings and child supervisions across continue-as-new and maintenance scan indexes".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql"),
                "\n",
                include_str!("../../migrations/postgres/0012_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/postgres/0013_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/postgres/0014_command_intents.sql"), "\n", include_str!("../../migrations/postgres/0015_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/postgres/0016_external_storage_bindings.sql"), "\n", include_str!("../../migrations/postgres/0017_child_supervisions.sql"), "\n", include_str!("../../migrations/postgres/0018_maintenance_scan_indexes.sql")
            )
            .into_sql_str(),
            false,
        )]);
        // The caller's transaction-scoped PostgreSQL advisory lock covers
        // the pre-migration recheck, ledger, DDL and marker together.
        migrations.set_locking(false);
        migrations
    })
}

// Exact released schema-17 bootstrap remains an admitted predecessor.
fn retained_v17_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            17,
            "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and scoped dispatch index and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings and child supervisions across continue-as-new".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql"),
                "\n",
                include_str!("../../migrations/postgres/0012_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/postgres/0013_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/postgres/0014_command_intents.sql"), "\n", include_str!("../../migrations/postgres/0015_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/postgres/0016_external_storage_bindings.sql"), "\n", include_str!("../../migrations/postgres/0017_child_supervisions.sql")
            )
            .into_sql_str(),
            false,
        )]);
        // The caller's transaction-scoped PostgreSQL advisory lock covers
        // the pre-migration recheck, ledger, DDL and marker together.
        migrations.set_locking(false);
        migrations
    })
}

// Exact released schema-16 bootstrap remains an admitted predecessor.
fn retained_v16_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            16,
            "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and scoped dispatch index and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql"),
                "\n",
                include_str!("../../migrations/postgres/0012_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/postgres/0013_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/postgres/0014_command_intents.sql"), "\n", include_str!("../../migrations/postgres/0015_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/postgres/0016_external_storage_bindings.sql")
            )
            .into_sql_str(),
            false,
        )]);
        // The caller's transaction-scoped PostgreSQL advisory lock covers
        // the pre-migration recheck, ledger, DDL and marker together.
        migrations.set_locking(false);
        migrations
    })
}

// Exact released schema-15 bootstrap remains an admitted predecessor.
fn retained_v15_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            15,
            "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and scoped dispatch index and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql"),
                "\n",
                include_str!("../../migrations/postgres/0012_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/postgres/0013_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/postgres/0014_command_intents.sql"), "\n", include_str!("../../migrations/postgres/0015_schedule_dispatch_summary.sql")
            )
            .into_sql_str(),
            false,
        )]);
        // The caller's transaction-scoped PostgreSQL advisory lock covers
        // the pre-migration recheck, ledger, DDL and marker together.
        migrations.set_locking(false);
        migrations
    })
}

/// The single native migration, which a takeover records as applied once
/// conversion has produced its schema.
pub(super) fn migration() -> &'static Migration {
    migrator().iter().next().expect("one native PostgreSQL migration")
}

/// The cumulative bootstrap an earlier native version recorded, byte for
/// byte, with the catalog captured from PostgreSQL for that version.
fn earlier_migration(version: i64) -> Option<(&'static Migration, &'static str)> {
    static V7: OnceLock<Migration> = OnceLock::new();
    static V8: OnceLock<Migration> = OnceLock::new();
    static V9: OnceLock<Migration> = OnceLock::new();
    static V10: OnceLock<Migration> = OnceLock::new();
    static V11: OnceLock<Migration> = OnceLock::new();
    static V12: OnceLock<Migration> = OnceLock::new();
    static V13: OnceLock<Migration> = OnceLock::new();
    static V14: OnceLock<Migration> = OnceLock::new();
    match version {
        30 => retained_v30_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0030_catalog.json"))),
        29 => retained_v29_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0029_catalog.json"))),
        28 => retained_v28_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0028_catalog.json"))),
        27 => retained_v27_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0027_catalog.json"))),
        26 => retained_v26_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0026_catalog.json"))),
        25 => retained_v25_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0025_catalog.json"))),
        24 => retained_v24_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0024_catalog.json"))),
        23 => retained_v23_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0023_catalog.json"))),
        22 => retained_v22_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0022_catalog.json"))),
        21 => retained_v21_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0021_catalog.json"))),
        20 => retained_v20_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0020_catalog.json"))),
        19 => retained_v19_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0019_catalog.json"))),
        18 => retained_v18_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0018_catalog.json"))),
        17 => retained_v17_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0017_catalog.json"))),
        16 => retained_v16_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0016_catalog.json"))),
        15 => retained_v15_migrator().iter().next().map(|migration| (migration, include_str!("../../migrations/postgres/0015_catalog.json"))),
        14 => Some((V14.get_or_init(|| Migration::new(
            14,
            "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and scoped dispatch index and bound run command contracts and task queue activity dispatch pauses and keyed command intents".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql"),
                "\n",
                include_str!("../../migrations/postgres/0012_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/postgres/0013_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/postgres/0014_command_intents.sql")
            )
            .into_sql_str(),
            false,
        )), include_str!("../../migrations/postgres/0014_catalog.json"))),

        13 => Some((V13.get_or_init(|| Migration::new(13,
            "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and scoped dispatch index and bound run command contracts and task queue activity dispatch pauses".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql"),
                "\n",
                include_str!("../../migrations/postgres/0012_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/postgres/0013_task_queue_pauses.sql")
            )
            .into_sql_str(),
            false,
        )), include_str!("../../migrations/postgres/0013_catalog.json"))),
        12 => Some((V12.get_or_init(|| Migration::new(12,
            "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and scoped dispatch index and bound run command contracts".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql"),
                "\n",
                include_str!("../../migrations/postgres/0012_run_command_contracts.sql")
            )
            .into_sql_str(),
            false,
        )), include_str!("../../migrations/postgres/0012_catalog.json"))),
        11 => Some((V11.get_or_init(|| Migration::new(11,
            "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and scoped dispatch index".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql")
            )
            .into_sql_str(),
            false,
        )), include_str!("../../migrations/postgres/0011_catalog.json"))),
        10 => Some((V10.get_or_init(|| {
            let previous = earlier_migration(9).expect("retained v9 schema").0;
            let previous_sql: &str = previous.sql.as_ref();
            let sql = format!("{previous_sql}\n{}", step(9).expect("compiled v10 step"));
            Migration::new(10,
                "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes".into(),
                MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false)
        }), include_str!("../../migrations/postgres/0010_catalog.json"))),
        9 => Some((
            V9.get_or_init(|| Migration::new(
                9,
                "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins".into(),
                MigrationType::Simple,
                concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql")
            ).into_sql_str(),
                false,
            )),
            include_str!("../../migrations/postgres/0009_catalog.json"),
        )),
        8 => Some((
            V8.get_or_init(|| Migration::new(
                8,
                "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions".into(),
                MigrationType::Simple,
                concat!(
                include_str!("../../migrations/postgres/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql")
            ).into_sql_str(),
                false,
            )),
            include_str!("../../migrations/postgres/0008_catalog.json"),
        )),

        7 => Some((
            V7.get_or_init(|| {
                Migration::new(
                    7,
                    "full frozen PHP PostgreSQL schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines and service admission counters".into(),
                    MigrationType::Simple,
                    concat!(
                        include_str!("../../migrations/postgres/0003_full_schema.sql"),
                        "\n",
                        include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
                        "\n",
                        include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                        "\n",
                        include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                        "\n",
                        include_str!("../../migrations/postgres/0007_service_calls.sql")
                    )
                    .into_sql_str(),
                    false,
                )
            }),
            include_str!("../../migrations/postgres/0007_catalog.json"),
        )),
        _ => None,
    }
}

/// The step file that moves a native database from `version` to the next.
fn step(version: i64) -> Option<&'static str> {
    match version {
        30 => Some(include_str!("../../migrations/postgres/0031_run_summary_outbox.sql")),
        29 => Some(include_str!("../../migrations/postgres/0030_waterline_sessions.sql")),
        28 => Some(include_str!("../../migrations/postgres/0029_namespace_workflow_deadline_limits.sql")),
        27 => Some(include_str!("../../migrations/postgres/0028_widen_workflow_deadline_durations.sql")),
        26 => Some(include_str!("../../migrations/postgres/0027_sdk_behavior_flag_activations.sql")),
        25 => Some(include_str!("../../migrations/postgres/0026_group_input_requirements.sql")),
        24 => Some(include_str!("../../migrations/postgres/0025_command_trace_parents.sql")),
        23 => Some(include_str!("../../migrations/postgres/0024_run_trace_origins.sql")),
        22 => Some(include_str!("../../migrations/postgres/0023_workflow_turns.sql")),
        21 => Some(include_str!("../../migrations/postgres/0022_namespace_activity_defaults.sql")),
        20 => Some(include_str!("../../migrations/postgres/0021_same_run_fence_index.sql")),
        19 => Some(include_str!("../../migrations/postgres/0020_child_summary_checkpoints.sql")),
        18 => Some(include_str!("../../migrations/postgres/0019_workflow_task_lease_loss.sql")),
        17 => Some(include_str!("../../migrations/postgres/0018_maintenance_scan_indexes.sql")),
        16 => Some(include_str!("../../migrations/postgres/0017_child_supervisions.sql")),
        15 => Some(include_str!("../../migrations/postgres/0016_external_storage_bindings.sql")),
        7 => Some(include_str!("../../migrations/postgres/0008_external_payload_deletions.sql")),
        8 => Some(include_str!("../../migrations/postgres/0009_task_ready_origin.sql")),
        9 => Some(include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql")),
        10 => Some(include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql")),
        11 => Some(include_str!("../../migrations/postgres/0012_run_command_contracts.sql")),
        12 => Some(include_str!("../../migrations/postgres/0013_task_queue_pauses.sql")),
        13 => Some(include_str!("../../migrations/postgres/0014_command_intents.sql")),
        14 => Some(include_str!("../../migrations/postgres/0015_schedule_dispatch_summary.sql")),
        _ => None,
    }
}

/// The native relations, indexes and ownership marker that a fresh
/// bootstrap adds after the frozen PHP layout. Takeover applies them to a
/// converted PHP database instead of running the whole migration.
pub(super) fn native_relations_sql() -> Result<String> {
    super::upgrade::native_relations(
        include_str!("../../migrations/postgres/0003_full_schema.sql"),
        "CREATE TABLE public.dw_server_schema ",
        concat!(
            include_str!("../../migrations/postgres/0004_worker_incarnations.sql"),
            "\n",
            include_str!("../../migrations/postgres/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/postgres/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/postgres/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/postgres/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/postgres/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/postgres/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/postgres/0011_scoped_dispatch_index.sql"),
                "\n",
                include_str!("../../migrations/postgres/0012_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/postgres/0013_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/postgres/0014_command_intents.sql"), "\n", include_str!("../../migrations/postgres/0015_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/postgres/0016_external_storage_bindings.sql"), "\n", include_str!("../../migrations/postgres/0017_child_supervisions.sql"), "\n", include_str!("../../migrations/postgres/0018_maintenance_scan_indexes.sql"), "\n", include_str!("../../migrations/postgres/0019_workflow_task_lease_loss.sql"), "\n", include_str!("../../migrations/postgres/0020_child_summary_checkpoints.sql"), "\n", include_str!("../../migrations/postgres/0021_same_run_fence_index.sql"), "\n", include_str!("../../migrations/postgres/0022_namespace_activity_defaults.sql"), "\n", include_str!("../../migrations/postgres/0023_workflow_turns.sql"),
                "\n", include_str!("../../migrations/postgres/0024_run_trace_origins.sql"),
                "\n", include_str!("../../migrations/postgres/0025_command_trace_parents.sql"),
                "\n", include_str!("../../migrations/postgres/0026_group_input_requirements.sql"),
                "\n", include_str!("../../migrations/postgres/0027_sdk_behavior_flag_activations.sql"),
                "\n", include_str!("../../migrations/postgres/0028_widen_workflow_deadline_durations.sql"),
                "\n", include_str!("../../migrations/postgres/0029_namespace_workflow_deadline_limits.sql"),
                "\n", include_str!("../../migrations/postgres/0030_waterline_sessions.sql"),
                "\n", include_str!("../../migrations/postgres/0031_run_summary_outbox.sql")
        ),
    )
}

fn runtime_pool_options() -> PgPoolOptions {
    runtime_pool_options_within(super::backend::ReplyBounds::RUNTIME)
}

/// The runtime pool's options with explicit reply bounds (tests shorten
/// them). A new connection starts with the statement reply bound and a
/// released one waits for SQLx's release ping only up to the release bound,
/// then is discarded (Server #1368).
pub(super) fn runtime_pool_options_within(bounds: super::backend::ReplyBounds) -> PgPoolOptions {
    super::backend::test_idle_connections_within(PgPoolOptions::new(), bounds)
        .max_connections(crate::statement_cache::REQUEST_CONNECTIONS)
        .acquire_timeout(Duration::from_secs(5))
        .after_connect(move |connection, _| {
            Box::pin(async move {
                connection.set_reply_timeout(Some(bounds.statement));
                Ok(())
            })
        })
        .after_release(move |connection, _| {
            Box::pin(async move {
                connection.set_reply_timeout(Some(bounds.release));
                Ok(true)
            })
        })
}

fn options(options: PgConnectOptions) -> PgConnectOptions {
    options
        .application_name("durable-workflow-rust-development")
        .options([
            ("search_path", "public"),
            ("timezone", "UTC"),
            ("lock_timeout", "5000ms"),
            ("statement_timeout", "30000ms"),
        ])
}

async fn catalog(connection: &mut PgConnection) -> Result<Catalog> {
    Ok(sqlx::query_as(CATALOG_QUERY).fetch_all(connection).await?)
}

pub(super) async fn php_source_catalog(connection: &mut PgConnection) -> Result<(Catalog, &'static str)> {
    verify_scope(connection).await?;
    if marked(connection).await? {
        return Err(refuse(StatusCode::CONFLICT, "upgrade_source_already_owned"));
    }
    let row_security: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND (c.relrowsecurity OR c.relforcerowsecurity))")
        .fetch_one(&mut *connection).await?;
    if row_security {
        return Err(refuse(
            StatusCode::CONFLICT,
            "upgrade_source_row_security_unqualified",
        ));
    }
    let native: Catalog =
        serde_json::from_str(include_str!("../../migrations/postgres/0008_catalog.json"))?;
    let expected: Catalog = native
        .into_iter()
        .filter(|(kind, name, _)| {
            if kind == "column" || kind == "constraint" {
                !super::upgrade::native_relation(name.split('.').next().unwrap_or(name))
            } else {
                !super::upgrade::native_object(name)
            }
        })
        .collect();
    let actual = catalog(connection).await?;
    let layout = super::upgrade::source_layout(
        &actual,
        expected,
        [
            include_str!("../../upgrade/php-2.8.0/postgres.json"),
            include_str!("../../upgrade/php-2.9.7/postgres.json"),
            include_str!("../../upgrade/php-2.11.1/postgres.json"),
            include_str!("../../upgrade/php-2.11.1-from-2.9.7/postgres.json"),
            include_str!("../../upgrade/php-2.11.3/postgres.json"),
            include_str!("../../upgrade/php-2.11.3-from-2.9.7/postgres.json"),
            include_str!("../../upgrade/php-2.11.8/postgres.json"),
            include_str!("../../upgrade/php-2.11.8-from-2.9.7/postgres.json"),
        ],
        |row| (row.0.clone(), row.1.clone()),
    )?;
    Ok((actual, layout))
}

pub(super) fn source_options(options: PgConnectOptions) -> PgConnectOptions {
    self::options(options)
}

async fn empty(connection: &mut PgConnection) -> Result<bool> {
    let occupied: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND c.relkind IN ('r','p','v','m','f','S')) OR EXISTS(SELECT 1 FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname='public')")
        .fetch_one(connection).await?;
    Ok(!occupied)
}

async fn marked(connection: &mut PgConnection) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND lower(c.relname)='dw_server_schema')")
        .fetch_one(connection).await?)
}

async fn verify_scope(connection: &mut PgConnection) -> Result<()> {
    let public: bool = sqlx::query_scalar("SELECT COALESCE(current_schema()='public',false)")
        .fetch_one(&mut *connection)
        .await?;
    if !public {
        return Err(refuse(
            StatusCode::CONFLICT,
            "postgres_public_schema_required",
        ));
    }
    // A PHP installation in another user schema must not be mistaken for an
    // empty database merely because this development path fixes search_path.
    let outside: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname NOT IN ('public','information_schema') AND left(n.nspname,3)<>'pg_' AND c.relkind IN ('r','p','v','m','f','S')) OR EXISTS(SELECT 1 FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname NOT IN ('public','information_schema') AND left(n.nspname,3)<>'pg_')")
        .fetch_one(connection).await?;
    if outside {
        return Err(refuse(
            StatusCode::CONFLICT,
            "existing_database_requires_qualified_takeover",
        ));
    }
    Ok(())
}

pub(super) async fn verify_history(connection: &mut PgConnection) -> Result<()> {
    let markers: Vec<(String, i64)> =
        sqlx::query_as("SELECT engine,version FROM public.dw_server_schema")
            .fetch_all(&mut *connection)
            .await?;
    if markers != [("rust-development".into(), VERSION)] {
        return Err(match markers.as_slice() {
            [(engine, version)] => super::schema_upgrade::marker_refusal(engine, *version, VERSION),
            _ => refuse(StatusCode::CONFLICT, "unsupported_rust_schema"),
        });
    }
    let applied: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
        "SELECT version,success,checksum FROM public._sqlx_migrations ORDER BY version",
    )
    .fetch_all(connection)
    .await?;
    if applied.len() != 1
        || applied[0].0 != VERSION
        || !applied[0].1
        || applied[0].2.as_slice() != migrator().iter().next().unwrap().checksum.as_ref()
    {
        return Err(refuse(
            StatusCode::CONFLICT,
            "native_migration_history_mismatch",
        ));
    }
    Ok(())
}

pub(super) async fn verify(connection: &mut PgConnection) -> Result<()> {
    verify_scope(connection).await?;
    verify_history(connection).await?;
    // A canonical catalog is captured with PostgreSQL itself, not inferred
    // from SQL text. It retains types, precision, defaults, indexes, foreign
    // keys and sequence ownership while excluding live rows/sequence values.
    let expected: Catalog =
        serde_json::from_str(include_str!("../../migrations/postgres/0031_catalog.json"))?;
    let actual = catalog(connection).await?;
    if actual != expected {
        return Err(refuse(
            StatusCode::CONFLICT,
            "native_schema_catalog_mismatch",
        ));
    }
    Ok(())
}

async fn preflight(connection: &mut PgConnection) -> Result<()> {
    verify_scope(connection).await?;
    if marked(connection).await? {
        verify(connection).await
    } else if empty(connection).await? {
        Ok(())
    } else {
        Err(refuse(
            StatusCode::CONFLICT,
            "existing_database_requires_qualified_takeover",
        ))
    }
}

async fn upgrade_marked(connection: &mut PgConnection) -> Result<i64> {
    use super::schema_upgrade::{DEVELOPMENT_ENGINE, marker_refusal};
    let markers: Vec<(String, i64)> =
        sqlx::query_as("SELECT engine,version FROM public.dw_server_schema")
            .fetch_all(&mut *connection)
            .await?;
    let [(engine, from)] = markers.as_slice() else {
        return Err(refuse(StatusCode::CONFLICT, "unsupported_rust_schema"));
    };
    let from = *from;
    if engine == DEVELOPMENT_ENGINE && from == VERSION {
        verify(connection).await?;
        return Ok(from);
    }
    let Some((earlier, earlier_catalog)) =
        earlier_migration(from).filter(|_| engine == DEVELOPMENT_ENGINE)
    else {
        return Err(marker_refusal(engine, from, VERSION));
    };
    let applied: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
        "SELECT version,success,checksum FROM public._sqlx_migrations ORDER BY version",
    )
    .fetch_all(&mut *connection)
    .await?;
    if applied != [(from, true, earlier.checksum.to_vec())] {
        return Err(refuse(
            StatusCode::CONFLICT,
            "native_migration_history_mismatch",
        ));
    }
    let expected: Catalog = serde_json::from_str(earlier_catalog)?;
    if catalog(connection).await? != expected {
        return Err(refuse(
            StatusCode::CONFLICT,
            "native_schema_catalog_mismatch",
        ));
    }
    for version in from..VERSION {
        let sql = step(version).ok_or(refuse(StatusCode::CONFLICT, "unsupported_rust_schema"))?;
        sqlx::raw_sql(sql).execute(&mut *connection).await?;
    }
    sqlx::query(super::schema_upgrade::RETIRE_LEGACY_WORKFLOW_POLLS_POSTGRES).execute(&mut *connection).await?;
    let migration = self::migration();
    sqlx::query("DELETE FROM public._sqlx_migrations WHERE version=$1")
        .bind(from)
        .execute(&mut *connection)
        .await?;
    sqlx::query("INSERT INTO public._sqlx_migrations(version,description,success,checksum,execution_time) VALUES ($1,$2,TRUE,$3,0)")
        .bind(migration.version)
        .bind(migration.description.as_ref())
        .bind(migration.checksum.as_ref())
        .execute(&mut *connection)
        .await?;
    verify(connection).await?;
    Ok(from)
}

/// Prepared native PostgreSQL storage, with a bounded connection pool.
/// This does not expose PostgreSQL HTTP execution yet.
pub struct PostgresStorage {
    pool: PgPool,
}

impl PostgresStorage {
    pub(super) fn into_pool(self) -> PgPool {
        self.pool
    }
    /// Inspect before opening a writable pool. The database must already exist;
    /// the only admitted schema is public, with no concurrent PHP writers.
    pub async fn open(connect_options: PgConnectOptions) -> Result<Self> {
        let connect_options = options(connect_options);
        let mut connection = PgConnection::connect_with(&connect_options).await?;
        let result = async {
            let mut read = connection
                .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                .await?;
            preflight(&mut read).await?;
            read.rollback().await?;
            Ok::<_, super::RuntimeError>(())
        }
        .await;
        connection.close().await?;
        result?;

        let pool = runtime_pool_options()
            .connect_with(connect_options)
            .await?;
        let result = async {
            let mut tx = pool.begin().await?;
            // Fixed product-specific key, scoped to this database. It is
            // released by PostgreSQL on commit, rollback or process death.
            sqlx::query("SELECT pg_advisory_xact_lock(4924501473315676162)")
                .execute(&mut *tx)
                .await?;
            verify_scope(&mut tx).await?;
            if marked(&mut tx).await? {
                verify(&mut tx).await?;
            } else if empty(&mut tx).await? {
                migrator().run(&mut *tx).await?;
                verify(&mut tx).await?;
            } else {
                return Err(refuse(
                    StatusCode::CONFLICT,
                    "existing_database_requires_qualified_takeover",
                ));
            }
            tx.commit().await?;
            Ok::<_, super::RuntimeError>(())
        }
        .await;
        if let Err(error) = result {
            pool.close().await;
            return Err(error);
        }
        Ok(Self { pool })
    }

    /// Open an initialized native database for an offline console command
    /// (Server #973). There is no bootstrap path: under the bootstrap
    /// advisory lock, the pool's own connection must find the native marker
    /// and the exact schema, or the database is refused as it is. A command
    /// that only reads checks in a read-only transaction, without the lock.
    pub(super) async fn open_existing(connect_options: PgConnectOptions, writable: bool) -> Result<PgPool> {
        let pool = runtime_pool_options()
            .max_connections(1)
            .connect_with(options(connect_options))
            .await?;
        let result = async {
            let mut tx = if writable {
                let mut tx = pool.begin().await?;
                sqlx::query("SELECT pg_advisory_xact_lock(4924501473315676162)")
                    .execute(&mut *tx)
                    .await?;
                tx
            } else {
                pool.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?
            };
            verify_scope(&mut tx).await?;
            if !marked(&mut tx).await? {
                return Err(refuse(StatusCode::CONFLICT, "native_schema_not_initialized"));
            }
            verify(&mut tx).await?;
            tx.commit().await?;
            Ok::<_, super::RuntimeError>(())
        }
        .await;
        if let Err(error) = result {
            pool.close().await;
            return Err(error);
        }
        Ok(pool)
    }

    /// Upgrade an earlier native schema version to this one, in one
    /// transaction under the bootstrap advisory lock. Returns the version
    /// found; a current database is only verified.
    pub(super) async fn upgrade(connect_options: PgConnectOptions) -> Result<i64> {
        let mut connection = PgConnection::connect_with(&options(connect_options)).await?;
        let result = async {
            let mut tx = connection.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(4924501473315676162)")
                .execute(&mut *tx)
                .await?;
            verify_scope(&mut tx).await?;
            if !marked(&mut tx).await? {
                return Err(refuse(
                    StatusCode::CONFLICT,
                    "native_schema_not_initialized",
                ));
            }
            let from = upgrade_marked(&mut tx).await?;
            tx.commit().await?;
            Ok::<_, super::RuntimeError>(from)
        }
        .await;
        connection.close().await?;
        result
    }

    /// Read-only inspection of an already initialized native database.
    /// It creates no ledger or schema and refuses empty/PHP databases.
    pub async fn check(connect_options: PgConnectOptions) -> Result<()> {
        let mut connection = PgConnection::connect_with(&options(connect_options)).await?;
        let result = async {
            let mut tx = connection
                .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                .await?;
            if !marked(&mut tx).await? {
                return Err(refuse(
                    StatusCode::CONFLICT,
                    "native_schema_not_initialized",
                ));
            }
            verify(&mut tx).await?;
            tx.rollback().await?;
            Ok::<_, super::RuntimeError>(())
        }
        .await;
        connection.close().await?;
        result
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn run_fence_predecessor_keeps_its_released_checksum() {
        let hex: String = earlier_migration(20).unwrap().0.checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/postgres/0020_checksum.txt").trim());
        assert!(!earlier_migration(20).unwrap().0.sql.as_ref().contains("dw_workflow_tasks_run_fence"));
        assert_eq!(migrator().iter().next().unwrap().sql.as_ref()
            .matches("CREATE INDEX dw_workflow_tasks_run_fence ON public.workflow_tasks USING btree (workflow_run_id, task_type, status);").count(), 1);
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_version_20_run_fence_index_upgrade_preserves_tasks() {
        let db = Database::new().await;
        version_database(&db, 20).await;
        let mut connection = db.connection().await;
        sqlx::query("INSERT INTO workflow_tasks(id,workflow_run_id,task_type,status,attempt_count) VALUES ('kept-task','run','workflow','leased',3)")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_upgrade_required");
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 20);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let task: (String, i32) = sqlx::query_as("SELECT status,attempt_count FROM workflow_tasks WHERE id='kept-task'")
            .fetch_one(&mut connection).await.unwrap();
        assert_eq!(task, ("leased".into(), 3));
        let definition: String = sqlx::query_scalar("SELECT indexdef FROM pg_indexes WHERE schemaname='public' AND indexname='dw_workflow_tasks_run_fence'")
            .fetch_one(&mut connection).await.unwrap();
        assert_eq!(definition, "CREATE INDEX dw_workflow_tasks_run_fence ON public.workflow_tasks USING btree (workflow_run_id, task_type, status)");
        sqlx::query("DROP INDEX dw_workflow_tasks_run_fence").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_catalog_mismatch");
        db.remove().await;
    }

    #[test]
    fn maintenance_scan_predecessor_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(17).unwrap().0.checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/postgres/0017_checksum.txt").trim());
        for index in ["dw_workflow_runs_status_deadline", "dw_activity_executions_status", "dw_workflow_run_summaries_retention"] {
            assert!(!earlier_migration(17).unwrap().0.sql.as_ref().contains(index));
            assert_eq!(migrator().iter().next().unwrap().sql.as_ref().matches(&format!("CREATE INDEX {index} ON public.")).count(), 1);
        }
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_child_checkpoint_upgrade_attests_trigger_code() {
        let db = Database::new().await;
        version_database(&db, 19).await;
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_upgrade_required");
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 19);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let kept: String = sqlx::query_scalar("SELECT description FROM workflow_namespaces WHERE name='kept'")
            .fetch_one(&mut connection).await.unwrap();
        assert_eq!(kept, "seeded at version 19");
        let checkpoints: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_child_summary_checkpoints")
            .fetch_one(&mut connection).await.unwrap();
        assert_eq!(checkpoints, 0);
        sqlx::query("CREATE OR REPLACE FUNCTION public.dw_track_child_summary_change() RETURNS trigger LANGUAGE plpgsql SET search_path = pg_catalog AS $$ BEGIN RETURN NULL; END; $$")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_catalog_mismatch");
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_task_lease_loss_upgrade_preserves_existing_tasks() {
        let db = Database::new().await;
        version_database(&db, 18).await;
        let mut connection = db.connection().await;
        sqlx::query("INSERT INTO workflow_tasks(id,workflow_run_id,task_type,status,attempt_count) VALUES ('legacy-task','run','workflow','leased',5)")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 18);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let task: (String, i32, i64, Option<chrono::NaiveDateTime>) = sqlx::query_as(
            "SELECT status,attempt_count,lost_lease_count,last_lease_lost_at FROM workflow_tasks WHERE id='legacy-task'",
        ).fetch_one(&mut connection).await.unwrap();
        assert_eq!(task, ("leased".into(), 5, 0, None));
        connection.close().await.unwrap();
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_version_17_maintenance_scan_indexes_upgrade_preserves_rows() {
        let db = Database::new().await;
        version_database(&db, 17).await;
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_upgrade_required");
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 17);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let kept: String = sqlx::query_scalar("SELECT description FROM workflow_namespaces WHERE name='kept'").fetch_one(&mut connection).await.unwrap();
        assert_eq!(kept, "seeded at version 17");
        let indexes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pg_indexes WHERE schemaname='public' AND indexname IN ('dw_workflow_runs_status_deadline','dw_activity_executions_status','dw_workflow_run_summaries_retention')")
            .fetch_one(&mut connection).await.unwrap();
        assert_eq!(indexes, 3);
        sqlx::query("DROP INDEX dw_activity_executions_status").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_catalog_mismatch");
        db.remove().await;
    }

    #[test]
    fn supervision_predecessor_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(16).unwrap().0.checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/postgres/0016_checksum.txt").trim());
        assert!(!earlier_migration(16).unwrap().0.sql.as_ref().contains("dw_child_supervisions"));
        assert_eq!(migrator().iter().next().unwrap().sql.as_ref().matches("CREATE TABLE public.dw_child_supervisions (").count(), 1);
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_version_16_child_supervisions_upgrade_preserves_rows() {
        let db = Database::new().await;
        version_database(&db, 16).await;
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_upgrade_required");
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 16);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let kept: String = sqlx::query_scalar("SELECT description FROM workflow_namespaces WHERE name='kept'").fetch_one(&mut connection).await.unwrap();
        assert_eq!(kept, "seeded at version 16");
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_child_supervisions").fetch_one(&mut connection).await.unwrap();
        assert_eq!(rows, 0);
        sqlx::query("ALTER TABLE dw_child_supervisions ADD COLUMN extra text").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_catalog_mismatch");
        db.remove().await;
    }

    #[test]
    fn storage_predecessor_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(15).unwrap().0.checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/postgres/0015_checksum.txt").trim());
    }
    use super::*;
    use futures_util::FutureExt;
    use sqlx::{
        ConnectOptions, SqlSafeStr,
        migrate::{Migrate, MigrateDatabase},
        postgres::Postgres,
    };
    use std::{process::Command, str::FromStr};

    struct Database {
        options: PgConnectOptions,
        url: String,
    }

    impl Database {
        async fn new() -> Self {
            let base = std::env::var("DW_TEST_POSTGRES_URL")
                .expect("explicit PostgreSQL qualification requires DW_TEST_POSTGRES_URL and a disposable create-database role");
            let base = PgConnectOptions::from_str(&base).unwrap();
            let name = format!(
                "dw_qualification_{}",
                ulid::Ulid::new().to_string().to_lowercase()
            );
            let options = options(base.database(&name));
            let url = options.to_url_lossy().to_string();
            Postgres::create_database(&url).await.unwrap();
            Self { options, url }
        }

        async fn connection(&self) -> PgConnection {
            PgConnection::connect_with(&self.options).await.unwrap()
        }

        async fn remove(self) {
            Postgres::drop_database(&self.url).await.unwrap();
        }
    }

    /// Server #1355, silent peer: a connection handed out after its
    /// pre-checkout ping went unanswered must see a reply within the bound, or
    /// its statement fails and the connection is replaced; it never holds the
    /// request until the operating system gives up on the peer. The proxy
    /// holds every reply once the pool's only connection has idled a second.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires disposable PostgreSQL; run qualification_ explicitly"]
    async fn qualification_a_connection_whose_ping_went_unanswered_fails_within_its_reply_bound() {
        use super::super::test_reply_gate::{ReplyGate, forward};
        use std::sync::{Arc, atomic::Ordering};
        let bound = Duration::from_secs(3);
        tokio::time::timeout(Duration::from_secs(30), async {
            let db = Database::new().await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let gate = Arc::new(ReplyGate::default());
            let proxy = tokio::spawn(forward(listener, format!("{}:{}", db.options.get_host(), db.options.get_port()), gate.clone()));
            let pool = super::super::backend::test_idle_connections_within(
                PgPoolOptions::new().max_connections(1).acquire_timeout(Duration::from_secs(5)),
                super::super::backend::ReplyBounds { unanswered_ping: bound, ..super::super::backend::ReplyBounds::RUNTIME },
            )
            .connect_with(db.options.clone().host("127.0.0.1").port(port))
            .await
            .unwrap();
            let mut connection = pool.acquire().await.unwrap();
            let silent: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *connection).await.unwrap();
            connection.return_to_pool().await;
            tokio::time::sleep(Duration::from_millis(1200)).await;
            gate.hold.store(true, Ordering::SeqCst);
            let started = tokio::time::Instant::now();
            let outcome = async {
                let mut connection = pool.acquire().await?;
                sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&mut *connection).await
            }
            .await;
            let waited = started.elapsed();
            gate.release();
            assert!(matches!(&outcome, Err(sqlx::Error::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut),
                "a silent peer fails the statement: {outcome:?}");
            let ceiling = super::super::backend::CHECKOUT_PING_BUDGET + bound + Duration::from_secs(2);
            assert!(waited < ceiling, "the statement failed within the bound: {waited:?}");
            let mut replacement = tokio::time::timeout(Duration::from_secs(10), pool.acquire()).await
                .expect("the silent connection's slot returns").unwrap();
            let next: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *replacement).await.unwrap();
            assert_ne!(next, silent, "the silent connection was discarded");
            drop(replacement);
            pool.close().await;
            proxy.abort();
            db.remove().await;
        })
        .await
        .expect("bounded silent-peer qualification");
    }

    /// Reply bounds short enough for a qualification (Server #1368).
    const SHORT_REPLIES: super::super::backend::ReplyBounds = super::super::backend::ReplyBounds {
        statement: Duration::from_secs(3),
        release: Duration::from_secs(3),
        ..super::super::backend::ReplyBounds::RUNTIME
    };

    type SilentPeer = (PgPool, std::sync::Arc<super::super::test_reply_gate::ReplyGate>, tokio::task::JoinHandle<()>);

    /// A one-connection runtime pool with `bounds`, behind a reply gate.
    async fn silent_peer_pool(db: &Database, bounds: super::super::backend::ReplyBounds) -> SilentPeer {
        use super::super::test_reply_gate::{ReplyGate, forward};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let gate = std::sync::Arc::new(ReplyGate::default());
        let proxy = tokio::spawn(forward(listener, format!("{}:{}", db.options.get_host(), db.options.get_port()), gate.clone()));
        let pool = super::runtime_pool_options_within(bounds).max_connections(1)
            .connect_with(db.options.clone().host("127.0.0.1").port(port)).await.unwrap();
        (pool, gate, proxy)
    }

    /// Lets every held reply through, closes the pool and the proxy and
    /// drops the database: run after the qualification's timed part, so a
    /// timeout still cleans up.
    async fn close_silent_peer_pool((pool, gate, proxy): SilentPeer, db: Database) {
        gate.release();
        let _ = tokio::time::timeout(Duration::from_secs(10), pool.close()).await;
        proxy.abort();
        db.remove().await;
    }

    async fn backend_pid(connection: &mut PgConnection) -> i32 {
        sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(connection).await.unwrap()
    }

    /// Server #1368, silent peer with a statement in flight: the statement
    /// fails within the statement reply bound and the connection is
    /// discarded, instead of holding the request until the operating system
    /// gives up on the peer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires disposable PostgreSQL; run qualification_ explicitly"]
    async fn qualification_a_statement_in_flight_on_a_silent_peer_fails_within_its_reply_bound() {
        use std::sync::atomic::Ordering;
        let db = Database::new().await;
        let peer = silent_peer_pool(&db, SHORT_REPLIES).await;
        let (pool, gate) = (&peer.0, &peer.1);
        let qualified = tokio::time::timeout(Duration::from_secs(30), async {
            let mut connection = pool.acquire().await.unwrap();
            let silent = backend_pid(&mut connection).await;
            gate.hold.store(true, Ordering::SeqCst);
            let started = tokio::time::Instant::now();
            let outcome = sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&mut *connection).await;
            let waited = started.elapsed();
            assert!(matches!(&outcome, Err(sqlx::Error::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut),
                "a silent peer fails the statement: {outcome:?}");
            assert!(waited >= SHORT_REPLIES.statement - Duration::from_millis(100)
                && waited < SHORT_REPLIES.statement + Duration::from_secs(2), "within the statement bound: {waited:?}");
            let returned = tokio::time::Instant::now();
            connection.return_to_pool().await;
            assert!(returned.elapsed() < Duration::from_secs(1), "a connection out of step is discarded at once");
            gate.release();
            let mut replacement = tokio::time::timeout(Duration::from_secs(10), pool.acquire()).await
                .expect("the silent connection's slot returns").unwrap();
            assert_ne!(backend_pid(&mut replacement).await, silent, "the silent connection was discarded");
        })
        .await;
        close_silent_peer_pool(peer, db).await;
        qualified.expect("bounded in-flight silent-peer qualification");
    }

    /// Server #1368, silent peer during release: SQLx's release ping goes
    /// unanswered. The return (what `ProbeConnection::finish` awaits before
    /// it frees a budget slot) ends within the release reply bound and the
    /// connection is discarded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires disposable PostgreSQL; run qualification_ explicitly"]
    async fn qualification_a_release_on_a_silent_peer_ends_within_its_reply_bound() {
        use std::sync::atomic::Ordering;
        let db = Database::new().await;
        let peer = silent_peer_pool(&db, SHORT_REPLIES).await;
        let (pool, gate) = (&peer.0, &peer.1);
        let qualified = tokio::time::timeout(Duration::from_secs(30), async {
            let mut connection = pool.acquire().await.unwrap();
            let silent = backend_pid(&mut connection).await;
            gate.hold.store(true, Ordering::SeqCst);
            let started = tokio::time::Instant::now();
            connection.return_to_pool().await;
            let waited = started.elapsed();
            assert!(waited >= SHORT_REPLIES.release - Duration::from_millis(100)
                && waited < SHORT_REPLIES.release + Duration::from_secs(2), "within the release bound: {waited:?}");
            gate.release();
            let mut replacement = tokio::time::timeout(Duration::from_secs(10), pool.acquire()).await
                .expect("the silent connection's slot returns").unwrap();
            assert_ne!(backend_pid(&mut replacement).await, silent, "the silent connection was discarded");
        })
        .await;
        close_silent_peer_pool(peer, db).await;
        qualified.expect("bounded release silent-peer qualification");
    }

    /// Server #1385, non-reading peer during a large write: the proxy stops
    /// reading from the client, and a payload larger than the loopback socket
    /// buffers stalls in `flush`. The send fails within the statement bound
    /// with `TimedOut` and the connection is discarded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires disposable PostgreSQL; run qualification_ explicitly"]
    async fn qualification_a_large_write_to_a_non_reading_peer_fails_within_its_bound() {
        use std::sync::atomic::Ordering;
        let db = Database::new().await;
        let peer = silent_peer_pool(&db, SHORT_REPLIES).await;
        let (pool, gate) = (&peer.0, &peer.1);
        let qualified = tokio::time::timeout(Duration::from_secs(30), async {
            let mut connection = pool.acquire().await.unwrap();
            let silent = backend_pid(&mut connection).await;
            let warm: i32 = sqlx::query_scalar("SELECT octet_length($1)")
                .bind(vec![b'x'; 1])
                .fetch_one(&mut *connection)
                .await
                .unwrap();
            assert_eq!(warm, 1);
            gate.hold_upstream.store(true, Ordering::SeqCst);
            let payload = vec![b'x'; 24 * 1024 * 1024];
            let started = tokio::time::Instant::now();
            let outcome = sqlx::query_scalar::<_, i32>("SELECT octet_length($1)")
                .bind(payload)
                .fetch_one(&mut *connection)
                .await;
            let waited = started.elapsed();
            assert!(
                matches!(&outcome, Err(sqlx::Error::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut && error.to_string().contains("did not accept a write")),
                "a non-reading peer fails the write flush: {outcome:?}"
            );
            assert!(
                waited >= SHORT_REPLIES.statement - Duration::from_millis(100)
                    && waited < SHORT_REPLIES.statement + Duration::from_secs(2),
                "within the statement bound: {waited:?}"
            );
            let returned = tokio::time::Instant::now();
            connection.return_to_pool().await;
            assert!(returned.elapsed() < Duration::from_secs(1), "a connection out of step is discarded at once");
            gate.release();
            let mut replacement = tokio::time::timeout(Duration::from_secs(10), pool.acquire()).await
                .expect("the stalled connection's slot returns").unwrap();
            assert_ne!(backend_pid(&mut replacement).await, silent, "the stalled connection was discarded");
        })
        .await;
        close_silent_peer_pool(peer, db).await;
        qualified.expect("bounded large-write qualification");
    }

    fn refused(result: Result<PostgresStorage>, expected: &str) {
        match result {
            Err(super::super::RuntimeError::Refused { reason, .. }) => assert_eq!(reason, expected),
            Err(error) => panic!("unexpected qualification error: {error}"),
            Ok(_) => panic!("unsafe database was accepted"),
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_dead_recent_pool_connection_exposes_error_and_idle_death_reconnects() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let db = Database::new().await;
            let mut observer = db.connection().await;
            sqlx::query("CREATE TABLE pool_write_probe(id BIGINT PRIMARY KEY)")
                .execute(&mut observer)
                .await
                .unwrap();
            for idle in [Duration::ZERO, Duration::from_millis(1100)] {
                let pool = super::super::backend::test_idle_connections(PgPoolOptions::new())
                    .max_connections(1)
                    .acquire_timeout(Duration::from_secs(5))
                    .connect_with(db.options.clone())
                    .await
                    .unwrap();
                let mut connection = pool.acquire().await.unwrap();
                let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut *connection)
                    .await
                    .unwrap();
                connection.return_to_pool().await;
                let returned = std::time::Instant::now();
                tokio::time::sleep(idle).await;
                let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
                    .bind(pid)
                    .fetch_one(&mut observer)
                    .await
                    .unwrap();
                assert!(terminated);
                tokio::time::timeout(Duration::from_millis(500), async {
                    loop {
                        let alive: bool = sqlx::query_scalar(
                            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid=$1)",
                        )
                        .bind(pid)
                        .fetch_one(&mut observer)
                        .await
                        .unwrap();
                        if !alive {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("the terminated backend must actually exit");
                if idle.is_zero() {
                    assert!(returned.elapsed() < Duration::from_secs(1));
                    let mut dead = pool.acquire().await.unwrap();
                    let failed_write = sqlx::query("INSERT INTO pool_write_probe VALUES (1)")
                        .execute(&mut *dead)
                        .await;
                    assert!(failed_write.is_err(), "recent disconnects must remain visible");
                    dead.return_to_pool().await;
                    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pool_write_probe")
                        .fetch_one(&mut observer)
                        .await
                        .unwrap();
                    assert_eq!(count, 0, "a failed write must not be retried");
                }
                let mut replacement = pool.acquire().await.unwrap();
                let next: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut *replacement)
                    .await
                    .unwrap();
                assert_ne!(next, pid);
                assert_eq!(pool.size(), 1);
                drop(replacement);
                pool.close().await;
            }
            observer.close().await.unwrap();
            db.remove().await;
        })
        .await
        .expect("bounded PostgreSQL pool disconnect/recovery qualification");
    }

    /// Server #1174: a runtime pool connection keeps a working set larger
    /// than SQLx's 100-entry default; no statement is parsed again.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_runtime_statement_cache_holds_the_hot_path() {
        // Simple protocol: the probe itself is neither prepared nor cached.
        const PREPARED: &str = "SELECT COUNT(*)::text || ':' || COALESCE(MAX(prepare_time)::text,'') FROM pg_prepared_statements WHERE statement LIKE 'SELECT $1::int8+%'";
        let db = Database::new().await;
        let capacity = crate::statement_cache::capacity(None, None).unwrap();
        let working_set: i64 = 180;
        assert!(working_set > 100 && working_set as usize <= capacity);
        let storage = PostgresStorage::open(db.options.clone().statement_cache_capacity(capacity)).await.unwrap();
        let pool = storage.into_pool();
        let mut connection = pool.acquire().await.unwrap();
        let mut first = None;
        for pass in 0..2 {
            for statement in 0..working_set {
                let sql = sqlx::AssertSqlSafe(format!("SELECT $1::int8+{statement}"));
                let value: i64 = sqlx::query_scalar(sql).bind(1_i64).fetch_one(&mut *connection).await.unwrap();
                assert_eq!(value, statement + 1);
            }
            let row = sqlx::Executor::fetch_one(&mut *connection, PREPARED).await.unwrap();
            let prepared: String = sqlx::Row::get(&row, 0);
            assert!(prepared.starts_with(&format!("{working_set}:")), "pass {pass}: {prepared}");
            // A statement evicted and parsed again would carry a later prepare_time.
            assert_eq!(first.get_or_insert_with(|| prepared.clone()), &prepared, "pass {pass}");
        }
        drop(connection);
        pool.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_activity_completion_snapshot_skips_readback() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_activity_completion_without_readback().await;
        store.qualify_sticky_completion_statements().await;
        store.qualify_replay_clock_statements().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_poll_cache_single_statement_writes() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_completion_waiting_status().await;
        store.qualify_authored_run_sequences().await;
        store.qualify_transaction_run_tags().await;
        store.qualify_query_poll_cache_writes().await;
        store.qualify_workflow_poll_cache_writes().await;
        store.qualify_summary_projection_bytes().await;
        store.qualify_summary_history_pages().await;
        store.qualify_summary_fold_cache().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_carried_activity_polls() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        // Keep the large debug qualification futures off the test thread's stack.
        Box::pin(store.qualify_carried_activity_polls()).await;
        Box::pin(store.qualify_carried_workflow_polls()).await;
        Box::pin(store.qualify_workflow_completion_carriers()).await;
        Box::pin(store.qualify_retained_workflow_poll_keys()).await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_activity_deliveries() {
        let db = Database::new().await;
        let writer = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        let reader = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        Box::pin(writer.qualify_activity_deliveries(&reader)).await;
        reader.close().await;
        writer.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_poll_transaction_counts() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_workflow_poll_transactions().await;
        store.qualify_first_candidate_batch().await;
        store.qualify_same_run_offer_fence().await;
        store.qualify_claim_history_sequence().await;
        store.qualify_fenced_registration_reuse().await;
        store.qualify_poll_registration_reads().await;
        store.qualify_expired_binding_replaced_in_place().await;
        store.qualify_query_poll_transactions().await;
        store.qualify_task_offer_key_usage().await;
        store.qualify_exact_update_validation_claim().await;
        store.qualify_execution_offer_receipts().await;
        store.qualify_condition_clock_offer_refusal().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL; run qualification_ explicitly"]
    async fn qualification_describe_is_coherent_and_returns_one_connection() {
        use super::super::{describe_snapshot_tests::reader_pool, store::Store};
        use std::sync::{Arc, atomic::AtomicUsize};
        let db = Database::new().await;
        let writer = Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        let checkouts = Arc::new(AtomicUsize::new(0));
        let pool = reader_pool(PgPoolOptions::new(),checkouts.clone())
            .connect_with(db.options.clone()).await.unwrap();
        let reader = Store::new(pool);
        reader.qualify_describe_snapshot(&writer,&checkouts,false).await;
        reader.close().await;
        writer.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_empty_query_poll_is_lock_free_only_when_proven() {
        let db = Database::new().await;
        let mut store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_empty_query_poll().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_transition_queue_preserves_reads_fifo_and_timeout_admission() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_transition_queue().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL transition queue qualification");
    }

    // Server #1683: run summaries projected after the transition commits on
    // this backend: byte-identical to the inline projection, repaired after
    // a crash between commit and projection, and applied only in version
    // order, with a deliberately broken guard caught.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_async_run_summary() {
        tokio::time::timeout(Duration::from_secs(180), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_async_run_summary().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL run summary qualification");
    }

    // Server #1683: group commit on this backend: every joinable kind in
    // one group, per-member fencing, a lost group retried alone, a member
    // needing its own transition retried behind its group, and wakes and
    // replies only after COMMIT.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_group_commit() {
        tokio::time::timeout(Duration::from_secs(180), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_group_commit().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL group commit qualification");
    }

    // Server #1181 (#1079 controls) on this backend: remembered history
    // follows every write and both savepoints rewind it, and a registration
    // replaced after a v2 continuation's admission declines it.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_continuation_v2_transition_state() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_remembered_history().await;
            // Server #1683: the run snapshot's invalidation rules.
            store.qualify_run_snapshot().await;
            store.qualify_v2_staged_group().await;
            store.qualify_v2_grouped_admission().await;
            store.close().await;
            let runtime = super::super::Runtime::open_postgres(db.options.clone(), "test-token".into()).await.unwrap();
            super::super::execution::continuation_atomic_tests::qualify_registration_replaced_after_admission(&runtime).await;
            runtime.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL v2 transition-state qualification");
    }

    // Server #1683: a v2 step's statements, savepoints included, do not
    // depend on the history length on this backend either.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_v2_step_statements() {
        tokio::time::timeout(Duration::from_secs(120), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            Box::pin(store.qualify_v2_statement_counts()).await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL v2 step statement qualification");
    }

    // Server #1683: held history polls share one timed read on this backend.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_shared_history_reads() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_shared_history_reads().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL shared history read qualification");
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_commit_handoff_and_history_allocation() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_commit_handoff().await;
            store.qualify_history_sequence_allocation().await;
            store.qualify_local_write_batches().await;
            store.qualify_authored_sequence_reads().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL commit/sequence qualification");
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_sweep_expiry_and_batch_bounds() {
        let db = Database::new().await;
        let mut store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_poll_sweeps().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_candidates_keep_index_order_without_run_scans() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_postgres_candidate_ranges().await;
            store.qualify_postgres_history_pages().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL ordered candidate qualification");
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_list_status_filters_seek_the_status_index() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_list_status_filters().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_maintenance_scans_seek_open_work_only() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_maintenance_scan_plans().await;
        store.close().await;
        db.remove().await;
    }

    // Server #1898: the periodic service-call recovery seeks the open status,
    // not the retained query and update calls.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_service_call_recovery_seeks_open_calls_only() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_service_call_recovery_plan().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_poll_query_plan_bounds() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_poll_query_plans().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_ready_age_origins_and_committed_poll_answers() {
        let db=Database::new().await;
        let mut store=super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_ready_age().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_schedule_list_complete_summary_and_join_plans() {
        let db=Database::new().await;
        let store=super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_schedule_list_summary().await;
        store.qualify_schedule_dispatch_summary().await;
        store.close().await;
        db.remove().await;
    }

    /// A request dropped while its transaction's `BEGIN` is in flight must not
    /// leave the pooled connection inside a transaction. With published SQLx
    /// 0.9.0 it did (vendor/sqlx-postgres/DURABLE-PATCH.md): the next borrower's
    /// probe ran inside it, native's read snapshot `BEGIN` then failed with
    /// 25001, and every later statement on that connection with 25P02.
    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_a_begin_cancelled_in_flight_leaves_no_transaction_behind() {
        let db = Database::new().await;
        let pool = super::super::backend::test_idle_connections(PgPoolOptions::new())
            .max_connections(1)
            .min_connections(0)
            .connect_with(db.options.clone())
            .await
            .unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&pool).await.unwrap();
        // The sleep holds the BEGIN's round trip open so the cancellation lands inside it.
        let cancelled = tokio::time::timeout(Duration::from_millis(300), pool.begin_with("BEGIN; SELECT pg_sleep(2)")).await;
        assert!(cancelled.is_err(), "the begin must still be in flight when it is cancelled");
        // The queued ROLLBACK leaves once the abandoned statement has answered.
        tokio::time::sleep(Duration::from_millis(3500)).await;

        let mut observer = db.connection().await;
        let state: Option<String> = sqlx::query_scalar("SELECT state FROM pg_stat_activity WHERE pid=$1")
            .bind(pid)
            .fetch_optional(&mut observer)
            .await
            .unwrap();
        assert_eq!(state.as_deref(), Some("idle"), "the pooled connection is still inside a transaction");

        // The scheduler's order on the same connection: a pooled probe, then a
        // read snapshot, then a pooled statement.
        let same: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&pool).await.unwrap();
        assert_eq!(same, pid);
        let mut read = pool.begin_with(<Postgres as super::super::backend::Backend>::READ_SNAPSHOT_BEGIN).await.unwrap();
        let one: i32 = sqlx::query_scalar("SELECT 1").fetch_one(&mut *read).await.unwrap();
        assert_eq!(one, 1);
        read.rollback().await.unwrap();
        let one: i32 = sqlx::query_scalar("SELECT 1").fetch_one(&pool).await.unwrap();
        assert_eq!(one, 1);

        observer.close().await.unwrap();
        pool.close().await;
        db.remove().await;
    }

    #[test]
    fn compiled_catalog_preserves_long_object_identities_and_int64_limits() {
        let rows: Catalog =
            serde_json::from_str(include_str!("../../migrations/postgres/0009_catalog.json"))
                .unwrap();
        let identities: std::collections::BTreeSet<_> =
            rows.iter().map(|(kind, name, _)| (kind, name)).collect();
        assert_eq!(
            identities.len(),
            rows.len(),
            "catalog keys were truncated or collided"
        );
        let sequence = rows
            .iter()
            .find(|(kind, name, _)| kind == "sequence" && name == "failed_jobs_id_seq")
            .unwrap();
        assert_eq!(sequence.2.0["max"].as_i64(), Some(i64::MAX));
        for name in [
            "workflow_worker_compatibility_heartbeats.workflow_worker_compatibility_heartbeats_pkey",
            "workflow_worker_compatibility_heartbeats.workflow_worker_compatibility_heartbeats_scope_unique",
        ] {
            assert!(identities.contains(&(&"constraint".to_owned(), &name.to_owned())));
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_read_snapshot_hides_later_commits_and_refuses_writes() {
        let database = Database::new().await;
        let mut writer = database.connection().await;
        sqlx::query("CREATE TABLE snapshot_probe (id BIGINT PRIMARY KEY)")
            .execute(&mut writer)
            .await
            .unwrap();
        let mut reader = database.connection().await;
        let mut read = reader
            .begin_with(<Postgres as super::super::backend::Backend>::READ_SNAPSHOT_BEGIN)
            .await
            .unwrap();
        let count = "SELECT COUNT(*) FROM snapshot_probe";
        let before: i64 = sqlx::query_scalar(count).fetch_one(&mut *read).await.unwrap();
        sqlx::query("INSERT INTO snapshot_probe VALUES (1)")
            .execute(&mut writer)
            .await
            .unwrap();
        let during: i64 = sqlx::query_scalar(count).fetch_one(&mut *read).await.unwrap();
        assert_eq!((before, during), (0, 0));
        assert!(
            sqlx::query("INSERT INTO snapshot_probe VALUES (2)")
                .execute(&mut *read)
                .await
                .is_err()
        );
        read.rollback().await.unwrap();
        let after: i64 = sqlx::query_scalar(count).fetch_one(&mut reader).await.unwrap();
        assert_eq!(after, 1);
        drop((reader, writer));
        database.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_concurrent_bootstrap_and_reopen() {
        let db = Database::new().await;
        let (a, b, c) = tokio::join!(
            PostgresStorage::open(db.options.clone()),
            PostgresStorage::open(db.options.clone()),
            PostgresStorage::open(db.options.clone())
        );
        let (a, b, c) = (a.unwrap(), b.unwrap(), c.unwrap());
        let mut connection = db.connection().await;
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(&mut connection)
            .await
            .unwrap();
        assert_eq!(rows, 1);
        verify(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        a.close().await;
        b.close().await;
        c.close().await;
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let reopened = PostgresStorage::open(db.options.clone()).await.unwrap();
        reopened.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_empty_check_and_existing_data_refusal() {
        let db = Database::new().await;
        assert!(PostgresStorage::check(db.options.clone()).await.is_err());
        let mut connection = db.connection().await;
        assert!(empty(&mut connection).await.unwrap());
        sqlx::raw_sql("CREATE TABLE acknowledged_php_data (id bigint PRIMARY KEY,payload text NOT NULL); INSERT INTO acknowledged_php_data VALUES (9007199254740993,'preserve acknowledged input')")
            .execute(&mut connection).await.unwrap();
        let before = catalog(&mut connection).await.unwrap();
        refused(
            PostgresStorage::open(db.options.clone()).await,
            "existing_database_requires_qualified_takeover",
        );
        assert_eq!(catalog(&mut connection).await.unwrap(), before);
        let row: (i64, String) = sqlx::query_as("SELECT id,payload FROM acknowledged_php_data")
            .fetch_one(&mut connection)
            .await
            .unwrap();
        assert_eq!(
            row,
            (9007199254740993, "preserve acknowledged input".into())
        );
        connection.close().await.unwrap();
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_custom_schema_data_cannot_be_treated_as_empty() {
        let db = Database::new().await;
        let mut connection = db.connection().await;
        sqlx::raw_sql("CREATE SCHEMA legacy_php; CREATE TABLE legacy_php.acknowledged (id bigint PRIMARY KEY); INSERT INTO legacy_php.acknowledged VALUES (9007199254740993)")
            .execute(&mut connection).await.unwrap();
        refused(
            PostgresStorage::open(db.options.clone()).await,
            "existing_database_requires_qualified_takeover",
        );
        assert!(
            empty(&mut connection).await.unwrap(),
            "refusal created objects in public"
        );
        let id: i64 = sqlx::query_scalar("SELECT id FROM legacy_php.acknowledged")
            .fetch_one(&mut connection)
            .await
            .unwrap();
        assert_eq!(id, 9007199254740993);
        connection.close().await.unwrap();
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_typed_values_and_read_only_role() {
        let db = Database::new().await;
        let storage = PostgresStorage::open(db.options.clone()).await.unwrap();
        let timestamp = chrono::NaiveDateTime::parse_from_str(
            "2026-10-09 12:34:56.123456",
            "%Y-%m-%d %H:%M:%S%.f",
        )
        .unwrap();
        let payload = serde_json::json!({"int64":9007199254740993_i64,"unicode":"雪 🦀","null":null,"nested":[true,{"text":"value"}]});
        sqlx::query("INSERT INTO workflow_instances(id,workflow_type,workflow_class,started_at,memo) VALUES ('typed-sentinel','echo','echo',$1,$2)")
            .bind(timestamp).bind(Json(&payload)).execute(&storage.pool).await.unwrap();
        storage.close().await;
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let row: (chrono::NaiveDateTime, Json<Value>) = sqlx::query_as(
            "SELECT started_at,memo FROM workflow_instances WHERE id='typed-sentinel'",
        )
        .fetch_one(&mut connection)
        .await
        .unwrap();
        assert_eq!(row, (timestamp, Json(payload)));

        let role = format!(
            "dw_readonly_{}",
            ulid::Ulid::new().to_string().to_lowercase()
        );
        // A fresh password for every run, from the operating system's secure
        // source (Server #779). It is hex, so it cannot leave the quoted
        // literal below, and the connection that sends it logs no statements.
        let mut secret = [0_u8; 32];
        getrandom::fill(&mut secret).unwrap();
        let password: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
        assert!(password.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let mut admin = PgConnection::connect_with(&db.options.clone().disable_statement_logging())
            .await
            .unwrap();
        // Names are generated solely from the fixed prefix and ULID alphabet.
        let grant = sqlx::AssertSqlSafe(format!(
            "CREATE ROLE {role} LOGIN PASSWORD '{password}'; GRANT USAGE ON SCHEMA public TO {role}; GRANT SELECT ON ALL TABLES IN SCHEMA public TO {role}"
        ));
        sqlx::raw_sql(grant.into_sql_str())
            .execute(&mut admin)
            .await
            .unwrap();
        let reader = db.options.clone().username(&role).password(&password);
        // The role's removal is attempted whether or not the checks pass.
        let checked = std::panic::AssertUnwindSafe(async {
            PostgresStorage::check(reader.clone()).await.unwrap();
            let mut read_connection = PgConnection::connect_with(&reader).await.unwrap();
            assert!(
                sqlx::query("DELETE FROM workflow_instances")
                    .execute(&mut read_connection)
                    .await
                    .is_err()
            );
            read_connection.close().await.unwrap();
        })
        .catch_unwind()
        .await;
        let cleanup = sqlx::AssertSqlSafe(format!(
            "REVOKE ALL ON ALL TABLES IN SCHEMA public FROM {role}; REVOKE ALL ON SCHEMA public FROM {role}; DROP ROLE {role}"
        ));
        let dropped = sqlx::raw_sql(cleanup.into_sql_str())
            .execute(&mut admin)
            .await
            .is_ok();
        let admin_closed = admin.close().await.is_ok();
        let closed = connection.close().await.is_ok() && admin_closed;
        let removed = std::panic::AssertUnwindSafe(db.remove())
            .catch_unwind()
            .await
            .is_ok();
        // Every cleanup step has run. A failed one is reported before a failed
        // check, without its error text, so the check cannot hide it.
        assert!(
            dropped && closed && removed,
            "cleanup failed (role dropped {dropped}, connections closed {closed}, database removed {removed}); checks passed {}",
            checked.is_ok()
        );
        if let Err(panic) = checked {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_corrupt_history_and_catalog_are_refused_without_writes() {
        for (mutation, reason) in [
            (
                "UPDATE dw_server_schema SET version=99",
                "native_schema_newer_than_binary",
            ),
            (
                "UPDATE dw_server_schema SET version=2",
                "unsupported_rust_schema",
            ),
            ("DELETE FROM dw_server_schema", "unsupported_rust_schema"),
            (
                "ALTER TABLE dw_query_cache DROP COLUMN expiration",
                "native_schema_catalog_mismatch",
            ),
            (
                "INSERT INTO dw_server_schema VALUES ('rust-development',2)",
                "unsupported_rust_schema",
            ),
            (
                "UPDATE _sqlx_migrations SET checksum=decode('00','hex')",
                "native_migration_history_mismatch",
            ),
            (
                "UPDATE _sqlx_migrations SET success=false",
                "native_migration_history_mismatch",
            ),
            (
                "INSERT INTO _sqlx_migrations SELECT 99,description,installed_on,success,checksum,execution_time FROM _sqlx_migrations",
                "native_migration_history_mismatch",
            ),
            (
                "ALTER TABLE workflow_instances DROP COLUMN memo",
                "native_schema_catalog_mismatch",
            ),
            (
                "ALTER TABLE workflow_runs ALTER COLUMN started_at TYPE timestamp(3)",
                "native_schema_catalog_mismatch",
            ),
            (
                "DROP INDEX dw_workflow_tasks_poll",
                "native_schema_catalog_mismatch",
            ),
            (
                "ALTER TABLE workflow_memos ALTER CONSTRAINT workflow_memos_workflow_run_id_foreign DEFERRABLE",
                "native_schema_catalog_mismatch",
            ),
            (
                "CREATE VIEW unknown_view AS SELECT 1 AS value",
                "native_schema_catalog_mismatch",
            ),
            (
                "ALTER SEQUENCE jobs_id_seq INCREMENT BY 2",
                "native_schema_catalog_mismatch",
            ),
            (
                "CREATE FUNCTION unexpected() RETURNS integer LANGUAGE sql AS 'SELECT 1'",
                "native_schema_catalog_mismatch",
            ),
            // Neither needs a public function, so only trigger/rule catalog rows see them.
            (
                "CREATE TRIGGER unexpected BEFORE UPDATE ON jobs FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger()",
                "native_schema_catalog_mismatch",
            ),
            (
                "CREATE RULE unexpected AS ON DELETE TO jobs DO INSTEAD NOTHING",
                "native_schema_catalog_mismatch",
            ),
        ] {
            let db = Database::new().await;
            let storage = PostgresStorage::open(db.options.clone()).await.unwrap();
            storage.close().await;
            let mut connection = db.connection().await;
            sqlx::raw_sql(mutation)
                .execute(&mut connection)
                .await
                .unwrap();
            let before = catalog(&mut connection).await.unwrap();
            let history: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
                "SELECT version,success,checksum FROM _sqlx_migrations ORDER BY version",
            )
            .fetch_all(&mut connection)
            .await
            .unwrap();
            refused(PostgresStorage::open(db.options.clone()).await, reason);
            assert_eq!(
                catalog(&mut connection).await.unwrap(),
                before,
                "{mutation}"
            );
            let after: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
                "SELECT version,success,checksum FROM _sqlx_migrations ORDER BY version",
            )
            .fetch_all(&mut connection)
            .await
            .unwrap();
            assert_eq!(
                after, history,
                "refusal rewrote migration history: {mutation}"
            );
            connection.close().await.unwrap();
            db.remove().await;
        }
    }

    #[tokio::test]
    #[ignore = "only invoked as a real subprocess by the interruption qualification"]
    async fn bootstrap_child() {
        let url = std::env::var("DW_SCHEMA_TEST_DATABASE").unwrap();
        let phase = std::env::var("DW_SCHEMA_TEST_PHASE").unwrap();
        let mut connection =
            PgConnection::connect_with(&options(PgConnectOptions::from_str(&url).unwrap()))
                .await
                .unwrap();
        let mut tx = connection.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(4924501473315676162)")
            .execute(&mut *tx)
            .await
            .unwrap();
        if phase == "ledger" {
            tx.ensure_migrations_table("_sqlx_migrations")
                .await
                .unwrap();
        } else {
            migrator().run(&mut *tx).await.unwrap();
            verify(&mut tx).await.unwrap();
        }
        // An actual server acknowledgement at a still-uncommitted boundary.
        // The parent waits for the receipt to exist, so it must appear with
        // its contents: write beside it and rename into place.
        let receipt = std::env::var("DW_SCHEMA_TEST_RECEIPT").unwrap();
        std::fs::write(format!("{receipt}.partial"), &phase).unwrap();
        std::fs::rename(format!("{receipt}.partial"), &receipt).unwrap();
        loop {
            std::thread::park();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_real_kill_rolls_back_bootstrap_and_releases_lock() {
        use std::os::unix::process::ExitStatusExt;
        for phase in ["ledger", "before-commit"] {
            let db = Database::new().await;
            let directory = tempfile::tempdir().unwrap();
            let receipt = directory.path().join("boundary");
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runtime::postgres::tests::bootstrap_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("DW_SCHEMA_TEST_DATABASE", &db.url)
                .env("DW_SCHEMA_TEST_PHASE", phase)
                .env("DW_SCHEMA_TEST_RECEIPT", &receipt)
                .spawn()
                .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            while !receipt.exists() && tokio::time::Instant::now() < deadline {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("child exited before {phase}: {status}");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if !receipt.exists() {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("child did not reach {phase}");
            }
            assert_eq!(std::fs::read_to_string(receipt).unwrap(), phase);
            child.kill().unwrap();
            assert_eq!(child.wait().unwrap().signal(), Some(9));
            let mut connection = db.connection().await;
            assert!(
                empty(&mut connection).await.unwrap(),
                "partial DDL survived {phase}"
            );
            connection.close().await.unwrap();
            let storage = PostgresStorage::open(db.options.clone()).await.unwrap();
            storage.close().await;
            PostgresStorage::check(db.options.clone()).await.unwrap();
            db.remove().await;
        }
    }

    use crate::runtime::upgrade::{fingerprint, queue_binding::QueueSourceConfig, takeover};

    const TAKEOVER_QUEUES: QueueSourceConfig<'static> = QueueSourceConfig {
        connection: "database",
        default_connection: "database",
        default_queue: "default",
    };

    /// The frozen PHP layout moved to PHP 2.9.7's by the changes PHP's own
    /// migrations make (upgrade/php-2.8.0 and php-2.9.7). Inspection
    /// must call it php-2.9.7.
    async fn php_297(db: &Database) -> PgConnection {
        php_release(db, &[PHP_280_CHANGES, QUEUE_DELIVERY]).await
    }

    /// PHP 2.8.0's changes to the frozen layout.
    const PHP_280_CHANGES: &str = "ALTER TABLE workflow_worker_registrations ADD COLUMN registration_token varchar(32);
         CREATE TABLE workflow_worker_registration_incarnations (token varchar(32) NOT NULL, namespace varchar(255) NOT NULL, worker_id varchar(255) NOT NULL, status varchar(32) NOT NULL, recovered_workflow_task_count integer NOT NULL DEFAULT 0, finished_at timestamp(6) without time zone, created_at timestamp(6) without time zone, updated_at timestamp(6) without time zone, PRIMARY KEY (token));
         CREATE INDEX workflow_worker_registration_incarnations_finished_at_index ON workflow_worker_registration_incarnations (finished_at);
         CREATE INDEX dw_worker_incarnation_scope_idx ON workflow_worker_registration_incarnations (namespace, worker_id);
         ALTER TABLE workflow_service_calls ADD COLUMN call_deadline_at timestamp(6) without time zone;
         CREATE INDEX wf_service_calls_deadline_idx ON workflow_service_calls (status, call_deadline_at);";
    /// Core 2.7.2's queue delivery reference (PHP 2.9.7).
    const QUEUE_DELIVERY: &str = "ALTER TABLE workflow_tasks ADD COLUMN queue_delivery_reference json;";
    /// Core 2.10's trace carriers (PHP 2.11.1), in its migrations' order.
    const TRACE_CARRIERS: &str = "ALTER TABLE workflow_runs ADD COLUMN observability_context json;
         ALTER TABLE workflow_commands ADD COLUMN observability_context json;
         ALTER TABLE workflow_tasks ADD COLUMN observability_context json;";
    /// PHP 2.11.3's changes (Core 2.14.2 and Server), in its migrations' order.
    const RELEASE_2113: &str = "ALTER TABLE workflow_failures ADD COLUMN message_full text;
         ALTER TABLE workflow_service_calls ADD COLUMN idempotency_scope_hash character(64);
         CREATE UNIQUE INDEX wf_service_calls_idem_scope_unique ON workflow_service_calls (idempotency_scope_hash);
         CREATE TABLE workflow_service_call_dispatches (service_call_id varchar(26) NOT NULL, state varchar(32) NOT NULL, dispatch_options json NOT NULL, attempt integer NOT NULL DEFAULT '1', max_attempts integer NOT NULL DEFAULT '1', available_at timestamp(6) without time zone NOT NULL, claim_generation bigint NOT NULL DEFAULT '0', claim_token character(64), claimed_at timestamp(6) without time zone, claim_expires_at timestamp(6) without time zone, authorized_catalog_revision character(64), authorized_policy_revision character(64), dispatch_attempted_at timestamp(6) without time zone, repair_available_at timestamp(6) without time zone, completed_at timestamp(6) without time zone, last_error text, created_at timestamp(6) without time zone, updated_at timestamp(6) without time zone, PRIMARY KEY (service_call_id));
         CREATE INDEX wf_service_dispatch_due_idx ON workflow_service_call_dispatches (state, available_at);
         CREATE INDEX wf_service_dispatch_claim_idx ON workflow_service_call_dispatches (state, claim_expires_at);
         CREATE INDEX wf_service_dispatch_repair_idx ON workflow_service_call_dispatches (state, repair_available_at);
         ALTER TABLE workflow_worker_sessions ADD COLUMN lease_owner_incarnation character(64);
         ALTER TABLE workflow_durable_streams ADD COLUMN reclaim_at timestamp(6) without time zone;
         CREATE INDEX wf_durable_streams_ns_reclaim_idx ON workflow_durable_streams (namespace, reclaim_at, id);";

    /// PHP 2.11.8's pending external payload deletions, as a published 2.11.8
    /// bootstrap creates them on PostgreSQL.
    const RELEASE_2118: &str = "CREATE TABLE runtime_external_payload_deletions (id varchar(26) NOT NULL, namespace varchar(191) NOT NULL, storage_uri text NOT NULL, storage_uri_sha256 varchar(64) NOT NULL, storage_policy json NOT NULL, attempts integer NOT NULL DEFAULT '0', failure_code varchar(255), created_at timestamp(0) without time zone, updated_at timestamp(0) without time zone, PRIMARY KEY (id));
         ALTER TABLE runtime_external_payload_deletions ADD CONSTRAINT runtime_payload_deletions_namespace_uri_unique UNIQUE (namespace, storage_uri_sha256);
         CREATE INDEX runtime_payload_deletions_namespace_created_index ON runtime_external_payload_deletions (namespace, created_at);";

    /// The frozen PHP layout with a release's changes applied in order.
    async fn php_release(db: &Database, changes: &[&'static str]) -> PgConnection {
        let frozen = include_str!("../../migrations/postgres/0003_full_schema.sql");
        let php = &frozen[..frozen.find("-- Native bookkeeping").unwrap()];
        let mut connection = db.connection().await;
        sqlx::raw_sql(php).execute(&mut connection).await.unwrap();
        for change in changes {
            sqlx::raw_sql(*change).execute(&mut connection).await.unwrap();
        }
        connection
    }

    /// PHP 2.11.1, fresh and as a 2.9.7 database upgrades to it: the trace
    /// carriers before or after 2.9.7's delivery reference.
    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_takeover_converts_php_2111_and_native_opens_it() {
        for (release, changes) in [
            ("php-2.11.1", [PHP_280_CHANGES, TRACE_CARRIERS, QUEUE_DELIVERY]),
            ("php-2.11.1-from-2.9.7", [PHP_280_CHANGES, QUEUE_DELIVERY, TRACE_CARRIERS]),
        ] {
            let db = Database::new().await;
            let mut connection = php_release(&db, &changes).await;
            sqlx::raw_sql(
                "INSERT INTO workflow_instances(id,workflow_class,workflow_type,namespace,current_run_id,run_count) VALUES ('traced','Traced','traced','default','01jrun0000000000000000000a',1);
                 INSERT INTO workflow_runs(id,workflow_instance_id,run_number,workflow_class,workflow_type,namespace,status,observability_context) VALUES ('01jrun0000000000000000000a','traced',1,'Traced','traced','default','completed','{\"traceparent\":\"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01\"}');
                 INSERT INTO workflow_tasks(id,workflow_run_id,namespace,task_type,status,observability_context) VALUES ('01jtask000000000000000000a','01jrun0000000000000000000a','default','workflow','completed','{\"traceparent\":\"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01\"}');
                 INSERT INTO workflow_worker_registrations(worker_id,namespace,task_queue,runtime,registration_token,created_at,updated_at) VALUES ('current','default','q','php','0123456789abcdef0123456789abcdef','2026-10-20 09:00:00','2026-10-20 09:00:00');
                 INSERT INTO workflow_worker_registration_incarnations VALUES ('0123456789abcdef0123456789abcdef','default','current','active',0,NULL,'2026-10-20 09:00:00','2026-10-20 09:00:00');
                 INSERT INTO workflow_worker_sessions(namespace,session_id,queue,status,lease_owner,lease_expires_at,ttl_expires_at,created_at,updated_at) VALUES ('default','held','q','active','current','2030-01-01 00:00:00','2030-01-01 00:00:00','2026-10-20 09:00:00','2026-10-20 09:00:00');
                 INSERT INTO workflow_service_calls(id,namespace,endpoint_name,service_name,operation_name,caller_namespace,target_namespace,status,outcome,operation_mode,accepted_at,call_deadline_at,created_at,updated_at) VALUES ('01m5wvy8d1j3dtr13es05kcall','default','pay','billing','charge','default','default','accepted','accepted','async','2026-10-26 10:00:00','2027-02-03 04:05:06.5','2026-10-26 10:00:00','2026-10-26 10:00:00');",
            )
            .execute(&mut connection)
            .await
            .unwrap();
            for statement in crate::runtime::runtime_credentials::PHP_CREDENTIAL_ROWS {
                sqlx::raw_sql(statement).execute(&mut connection).await.unwrap();
            }
            connection.close().await.unwrap();
            let fingerprint = backup_fingerprint(&db).await;
            let report = takeover::take_over_postgres(db.options.clone(), &fingerprint, &TAKEOVER_QUEUES)
                .await
                .unwrap();
            assert_eq!(report["status"], "taken_over", "{report}");
            assert_eq!(report["source_layout"], release);
            assert_eq!(report["converted"]["observability_contexts_removed"], 2, "{report}");
            assert_eq!(report["converted"]["session_holders_recorded"], 1, "{report}");
            assert_eq!(report["converted"]["service_call_deadlines_copied"], 1, "{report}");
            let mut connection = db.connection().await;
            let deadline: (String, String) = sqlx::query_as("SELECT namespace,to_char(call_deadline_at,'YYYY-MM-DD HH24:MI:SS.US') FROM dw_service_call_deadlines WHERE service_call_id='01m5wvy8d1j3dtr13es05kcall'")
                .fetch_one(&mut connection).await.unwrap();
            assert_eq!(deadline, ("default".to_owned(), "2027-02-03 04:05:06.500000".to_owned()));
            let holder: String = sqlx::query_scalar("SELECT incarnation FROM dw_worker_session_holders WHERE namespace='default' AND session_id='held'")
                .fetch_one(&mut connection).await.unwrap();
            assert_eq!(holder, super::super::worker_sessions::incarnation_digest("0123456789abcdef0123456789abcdef"));
            let carriers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM information_schema.columns WHERE table_schema='public' AND column_name IN ('observability_context','queue_delivery_reference')")
                .fetch_one(&mut connection).await.unwrap();
            assert_eq!(carriers, 0, "{release}: the PHP-only columns are gone");
            connection.close().await.unwrap();
            let storage = PostgresStorage::open(db.options.clone()).await.unwrap();
            storage.close().await;
            PostgresStorage::check(db.options.clone()).await.unwrap();
            let runtime = crate::runtime::Runtime::open_postgres(db.options.clone(), "test-token".into()).await.unwrap();
            crate::runtime::runtime_credentials::assert_php_credentials_served(&runtime).await;
            runtime.close().await;
            db.remove().await;
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_takeover_converts_php_2113_and_native_opens_it() {
        for (release, changes) in [
            ("php-2.11.3", [PHP_280_CHANGES, TRACE_CARRIERS, QUEUE_DELIVERY, RELEASE_2113]),
            ("php-2.11.3-from-2.9.7", [PHP_280_CHANGES, QUEUE_DELIVERY, TRACE_CARRIERS, RELEASE_2113]),
        ] {
            let db = Database::new().await;
            let mut connection = php_release(&db, &changes).await;
            let recorded = super::super::worker_sessions::incarnation_digest("0123456789abcdef0123456789abcdef");
            for statement in [
                "INSERT INTO workflow_worker_registrations(worker_id,namespace,task_queue,runtime,registration_token,created_at,updated_at) VALUES ('current','default','q','php','0123456789abcdef0123456789abcdef','2026-10-20 09:00:00','2026-10-20 09:00:00')".to_owned(),
                "INSERT INTO workflow_worker_registration_incarnations VALUES ('0123456789abcdef0123456789abcdef','default','current','active',0,NULL,'2026-10-20 09:00:00','2026-10-20 09:00:00')".to_owned(),
                format!("INSERT INTO workflow_worker_sessions(namespace,session_id,queue,status,lease_owner,lease_owner_incarnation,lease_expires_at,ttl_expires_at,created_at,updated_at) VALUES ('default','held','q','active','current','{recorded}','2030-01-01 00:00:00','2030-01-01 00:00:00','2026-10-20 09:00:00','2026-10-20 09:00:00')"),
                "INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,exception_class,message,file,message_full,created_at,updated_at) VALUES ('01m5wvy8d1j3dtr13es05kfail','01jrun0000000000000000000a','activity_execution','a','activity','RuntimeException','preview','','base64:ZnVsbA==','2026-10-26 10:00:00','2026-10-26 10:00:00')".to_owned(),
                "INSERT INTO workflow_service_calls(id,namespace,endpoint_name,service_name,operation_name,caller_namespace,target_namespace,status,outcome,operation_mode,idempotency_key,idempotency_scope_hash,accepted_at,completed_at,created_at,updated_at) VALUES ('01m5wvy8d1j3dtr13es05kcall','default','pay','billing','charge','default','default','completed','succeeded','async','order-1','0000000000000000000000000000000000000000000000000000000000000001','2026-10-26 10:00:00','2026-10-26 10:00:01','2026-10-26 10:00:00','2026-10-26 10:00:01')".to_owned(),
                "INSERT INTO workflow_service_call_dispatches(service_call_id,state,dispatch_options,available_at,completed_at,created_at,updated_at) VALUES ('01m5wvy8d1j3dtr13es05kcall','completed','{}','2026-10-26 10:00:00','2026-10-26 10:00:01','2026-10-26 10:00:00','2026-10-26 10:00:01')".to_owned(),
            ] {
                sqlx::raw_sql(sqlx::AssertSqlSafe(statement)).execute(&mut connection).await.unwrap();
            }
            connection.close().await.unwrap();
            let fingerprint = backup_fingerprint(&db).await;
            let report = takeover::take_over_postgres(db.options.clone(), &fingerprint, &TAKEOVER_QUEUES)
                .await
                .unwrap();
            assert_eq!(report["status"], "taken_over", "{report}");
            assert_eq!(report["source_layout"], release);
            assert_eq!(report["converted"]["session_holders_recorded"], 1, "{report}");
            assert_eq!(report["converted"]["full_failure_messages_removed"], 1, "{report}");
            assert_eq!(report["converted"]["service_call_dispatches_removed"], 1, "{report}");
            let mut connection = db.connection().await;
            let holder: String = sqlx::query_scalar("SELECT incarnation FROM dw_worker_session_holders WHERE namespace='default' AND session_id='held'")
                .fetch_one(&mut connection).await.unwrap();
            assert_eq!(holder, recorded);
            let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM information_schema.columns WHERE table_schema='public' AND (table_name,column_name) IN (('workflow_failures','message_full'),('workflow_service_calls','idempotency_scope_hash'),('workflow_worker_sessions','lease_owner_incarnation'),('workflow_durable_streams','reclaim_at'))")
                .fetch_one(&mut connection).await.unwrap();
            let dispatches: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM information_schema.tables WHERE table_schema='public' AND table_name='workflow_service_call_dispatches'")
                .fetch_one(&mut connection).await.unwrap();
            assert_eq!((left, dispatches), (0, 0), "{release}: PHP 2.11.3's additions are gone");
            connection.close().await.unwrap();
            let storage = PostgresStorage::open(db.options.clone()).await.unwrap();
            storage.close().await;
            PostgresStorage::check(db.options.clone()).await.unwrap();
            db.remove().await;
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_takeover_carries_php_2118_pending_deletions_over() {
        for (release, changes) in [
            ("php-2.11.8", [PHP_280_CHANGES, TRACE_CARRIERS, QUEUE_DELIVERY, RELEASE_2113, RELEASE_2118]),
            ("php-2.11.8-from-2.9.7", [PHP_280_CHANGES, QUEUE_DELIVERY, TRACE_CARRIERS, RELEASE_2113, RELEASE_2118]),
        ] {
            let db = Database::new().await;
            let mut connection = php_release(&db, &changes).await;
            for statement in [
                "INSERT INTO workflow_worker_registrations(worker_id,namespace,task_queue,runtime,registration_token,created_at,updated_at) VALUES ('current','default','q','php','0123456789abcdef0123456789abcdef','2026-10-20 09:00:00','2026-10-20 09:00:00')",
                "INSERT INTO workflow_worker_registration_incarnations VALUES ('0123456789abcdef0123456789abcdef','default','current','active',0,NULL,'2026-10-20 09:00:00','2026-10-20 09:00:00')",
                r#"INSERT INTO runtime_external_payload_deletions VALUES ('01m5wvy8d1j3dtr13es05kdel1','default','file:///payloads/default/a','aaaa','{"driver":"local","enabled":true}',0,NULL,'2026-11-01 10:00:00','2026-11-01 10:00:00')"#,
                r#"INSERT INTO runtime_external_payload_deletions VALUES ('01m5wvy8d1j3dtr13es05kdel2','gone','file:///payloads/gone/b','bbbb','{"driver":"local"}',3,'backup_hold','2026-11-01 09:00:00','2026-11-01 09:30:00')"#,
            ] {
                sqlx::raw_sql(statement).execute(&mut connection).await.unwrap();
            }
            connection.close().await.unwrap();
            let fingerprint = backup_fingerprint(&db).await;
            let report = takeover::take_over_postgres(db.options.clone(), &fingerprint, &TAKEOVER_QUEUES)
                .await
                .unwrap();
            assert_eq!(report["status"], "taken_over", "{report}");
            assert_eq!(report["source_layout"], release);
            assert_eq!(report["converted"]["external_payload_deletions_copied"], 2, "{report}");
            let mut connection = db.connection().await;
            let copied: Vec<(String, i64, Option<String>, String, String)> = sqlx::query_as("SELECT id,attempts,failure_code,storage_policy,to_char(updated_at,'YYYY-MM-DD HH24:MI:SS') FROM dw_external_payload_deletions ORDER BY id")
                .fetch_all(&mut connection).await.unwrap();
            assert_eq!(copied.len(), 2, "{release}");
            assert_eq!((copied[0].1, copied[0].2.as_deref()), (0, None));
            assert_eq!(serde_json::from_str::<Value>(&copied[0].3).unwrap(), serde_json::json!({"driver":"local","enabled":true}));
            assert_eq!((copied[1].1, copied[1].2.as_deref(), copied[1].4.as_str()), (3, Some("backup_hold"), "2026-11-01 09:30:00"));
            let left: bool = sqlx::query_scalar("SELECT to_regclass('public.runtime_external_payload_deletions') IS NOT NULL")
                .fetch_one(&mut connection).await.unwrap();
            assert!(!left, "{release}: PHP's table is gone");
            connection.close().await.unwrap();
            PostgresStorage::check(db.options.clone()).await.unwrap();
            db.remove().await;
        }
    }

    async fn backup_fingerprint(db: &Database) -> String {
        fingerprint::fingerprint_postgres(db.options.clone())
            .await
            .unwrap()["fingerprint"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// Every row and the physical schema, for byte-for-byte comparisons.
    async fn source_state(db: &Database) -> (Catalog, String) {
        let mut connection = db.connection().await;
        let state = (
            catalog(&mut connection).await.unwrap(),
            backup_fingerprint(db).await,
        );
        connection.close().await.unwrap();
        state
    }

    fn takeover_refused(result: Result<Value>, expected: &str) {
        match result {
            Err(super::super::RuntimeError::Refused { reason, .. }) => assert_eq!(reason, expected),
            Err(error) => panic!("unexpected takeover error: {error}"),
            Ok(report) => panic!("takeover was accepted: {report}"),
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_takeover_converts_php_297_and_native_opens_it() {
        let db = Database::new().await;
        let mut connection = php_297(&db).await;
        sqlx::raw_sql(
            "INSERT INTO workflow_worker_registrations(worker_id,namespace,task_queue,runtime,registration_token,created_at,updated_at) VALUES ('current','default','q','php','0123456789abcdef0123456789abcdef','2026-10-20 09:00:00','2026-10-20 09:00:00');
             INSERT INTO workflow_worker_registrations(worker_id,namespace,task_queue,runtime,created_at,updated_at) VALUES ('older','default','q','php','2026-10-20 09:00:00','2026-10-20 09:00:00');
             INSERT INTO workflow_worker_registration_incarnations VALUES ('0123456789abcdef0123456789abcdef','default','current','active',0,NULL,'2026-10-20 09:00:00','2026-10-20 09:00:00');
             INSERT INTO workflow_worker_registration_incarnations VALUES ('11111111111111111111111111111111','default','current','superseded',0,'2026-10-20 08:00:00','2026-10-20 07:00:00','2026-10-20 08:00:00');
             INSERT INTO workflow_worker_registration_incarnations VALUES ('22222222222222222222222222222222','default','gone','deregistered',3,'2026-10-20 08:30:00','2026-10-20 07:00:00','2026-10-20 08:30:00');",
        )
        .execute(&mut connection)
        .await
        .unwrap();
        connection.close().await.unwrap();
        let fingerprint = backup_fingerprint(&db).await;
        let report = takeover::take_over_postgres(db.options.clone(), &fingerprint, &TAKEOVER_QUEUES)
            .await
            .unwrap();
        assert_eq!(report["status"], "taken_over", "{report}");
        assert_eq!(report["backend"], "pgsql");
        assert_eq!(report["source_layout"], "php-2.9.7");
        assert_eq!(report["converted"]["incarnations_copied"], 3, "{report}");
        assert_eq!(report["converted"]["incarnations_created"], 1, "{report}");
        let mut connection = db.connection().await;
        let incarnations: Vec<(String, String, String, Option<i64>, bool)> = sqlx::query_as(
            "SELECT token,worker_id,status,recovered_workflow_task_count,finished_at IS NOT NULL FROM dw_worker_registration_incarnations ORDER BY worker_id,status",
        )
        .fetch_all(&mut connection)
        .await
        .unwrap();
        assert_eq!(incarnations.len(), 4, "{incarnations:?}");
        // The current worker keeps its PHP token; the retired ones keep their state.
        assert!(incarnations.contains(&(
            "0123456789abcdef0123456789abcdef".into(),
            "current".into(),
            "active".into(),
            None,
            false
        )));
        assert!(incarnations.contains(&(
            "22222222222222222222222222222222".into(),
            "gone".into(),
            "deregistered".into(),
            Some(3),
            true
        )));
        assert!(incarnations.iter().any(|row| row.1 == "current" && row.2 == "superseded" && row.3.is_none() && row.4));
        assert!(incarnations.iter().any(|row| row.1 == "older" && row.2 == "active" && row.0.len() == 32));
        connection.close().await.unwrap();
        let storage = PostgresStorage::open(db.options.clone()).await.unwrap();
        storage.close().await;
        PostgresStorage::check(db.options.clone()).await.unwrap();
        // A second takeover finds a native database.
        takeover_refused(
            takeover::take_over_postgres(db.options.clone(), &fingerprint, &TAKEOVER_QUEUES).await,
            "upgrade_source_already_owned",
        );
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_takeover_keeps_php_catalog_rows_that_native_then_serves() {
        let db = Database::new().await;
        let mut connection = php_297(&db).await;
        for statement in crate::runtime::service_endpoints::PHP_CATALOG_ROWS {
            sqlx::raw_sql(statement).execute(&mut connection).await.unwrap();
        }
        connection.close().await.unwrap();
        let fingerprint = backup_fingerprint(&db).await;
        let report = takeover::take_over_postgres(db.options.clone(), &fingerprint, &TAKEOVER_QUEUES).await.unwrap();
        assert_eq!(report["status"], "taken_over", "{report}");
        let runtime = crate::runtime::Runtime::open_postgres(db.options.clone(), "test-token".into()).await.unwrap();
        crate::runtime::service_endpoints::assert_php_catalog_served(&runtime).await;
        runtime.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_takeover_of_the_frozen_layout_adds_only_native_relations() {
        let db = Database::new().await;
        let frozen = include_str!("../../migrations/postgres/0003_full_schema.sql");
        let mut connection = db.connection().await;
        sqlx::raw_sql(&frozen[..frozen.find("-- Native bookkeeping").unwrap()])
            .execute(&mut connection)
            .await
            .unwrap();
        connection.close().await.unwrap();
        let fingerprint = backup_fingerprint(&db).await;
        let report = takeover::take_over_postgres(db.options.clone(), &fingerprint, &TAKEOVER_QUEUES)
            .await
            .unwrap();
        assert_eq!(report["source_layout"], "frozen", "{report}");
        PostgresStorage::check(db.options.clone()).await.unwrap();
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_takeover_refusals_leave_the_php_database_unchanged() {
        let db = Database::new().await;
        php_297(&db).await.close().await.unwrap();
        let fingerprint = backup_fingerprint(&db).await;
        let original = source_state(&db).await;
        takeover_refused(
            takeover::take_over_postgres(db.options.clone(), &format!("sha256:{}", "0".repeat(64)), &TAKEOVER_QUEUES).await,
            "upgrade_backup_fingerprint_mismatch",
        );
        takeover_refused(
            takeover::take_over_postgres(db.options.clone(), "not-a-fingerprint", &TAKEOVER_QUEUES).await,
            "upgrade_backup_fingerprint_required",
        );
        assert_eq!(source_state(&db).await, original);
        // A PHP connection still holding a table refuses the takeover within
        // the lock wait instead of stalling it.
        let mut php = db.connection().await;
        sqlx::raw_sql("BEGIN; LOCK TABLE jobs IN ROW EXCLUSIVE MODE")
            .execute(&mut php)
            .await
            .unwrap();
        takeover_refused(
            takeover::take_over_postgres(db.options.clone(), &fingerprint, &TAKEOVER_QUEUES).await,
            "upgrade_source_in_use",
        );
        sqlx::raw_sql("ROLLBACK").execute(&mut php).await.unwrap();
        // A write after the backup changes the digest, so the old one is refused.
        sqlx::raw_sql("INSERT INTO migrations(migration,batch) VALUES ('after-backup',9)")
            .execute(&mut php)
            .await
            .unwrap();
        let written = source_state(&db).await;
        takeover_refused(
            takeover::take_over_postgres(db.options.clone(), &fingerprint, &TAKEOVER_QUEUES).await,
            "upgrade_backup_fingerprint_mismatch",
        );
        assert_eq!(source_state(&db).await, written);
        php.close().await.unwrap();
        db.remove().await;
        for (statement, expected) in [
            (
                "INSERT INTO runtime_external_payloads(id,namespace,storage_uri,storage_uri_sha256,codec,sha256,size_bytes) VALUES ('p','default','s3://b/k','x','avro','y',1)",
                "upgrade_source_external_payloads_unsupported",
            ),
            (
                // Native runs cron schedules and their search attributes, but
                // not attributes its schedule creation refuses (Server #2006).
                "INSERT INTO workflow_schedules(id,schedule_id,namespace,spec,action,status,overlap_policy,jitter_seconds,search_attributes) VALUES ('s','nightly','default','{\"cron_expressions\":[\"0 2 * * *\"],\"timezone\":\"UTC\"}','{\"workflow_type\":\"echo\",\"task_queue\":\"default\",\"input\":{\"codec\":\"avro\",\"blob\":\"AA==\"},\"execution_timeout_seconds\":3600,\"run_timeout_seconds\":600}','active','skip',0,'{\"Customer\":{\"id\":1}}')",
                "upgrade_source_schedules_unsupported",
            ),
        ] {
            let db = Database::new().await;
            let mut connection = php_297(&db).await;
            sqlx::raw_sql(statement).execute(&mut connection).await.unwrap();
            connection.close().await.unwrap();
            let fingerprint = backup_fingerprint(&db).await;
            let before = source_state(&db).await;
            takeover_refused(
                takeover::take_over_postgres(db.options.clone(), &fingerprint, &TAKEOVER_QUEUES).await,
                expected,
            );
            assert_eq!(source_state(&db).await, before, "{expected}");
            db.remove().await;
        }
    }

    #[tokio::test]
    #[ignore = "only invoked as a real subprocess by the takeover interruption qualification"]
    async fn takeover_child() {
        let url = std::env::var("DW_TAKEOVER_TEST_DATABASE").unwrap();
        let fingerprint = std::env::var("DW_TAKEOVER_TEST_FINGERPRINT").unwrap();
        // Parks just before the commit, where the parent kills this process.
        let report = takeover::take_over_postgres(
            PgConnectOptions::from_str(&url).unwrap(),
            &fingerprint,
            &TAKEOVER_QUEUES,
        )
        .await;
        panic!("takeover returned instead of parking: {report:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_takeover_killed_before_commit_leaves_php_and_retries() {
        use std::os::unix::process::ExitStatusExt;
        let db = Database::new().await;
        php_297(&db).await.close().await.unwrap();
        let fingerprint = backup_fingerprint(&db).await;
        let original = source_state(&db).await;
        let directory = tempfile::tempdir().unwrap();
        let receipt = directory.path().join("boundary");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::postgres::tests::takeover_child",
                "--ignored",
                "--nocapture",
            ])
            .env("DW_TAKEOVER_TEST_DATABASE", &db.url)
            .env("DW_TAKEOVER_TEST_FINGERPRINT", &fingerprint)
            .env("DW_TAKEOVER_TEST_RECEIPT", &receipt)
            .spawn()
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while !receipt.exists() && tokio::time::Instant::now() < deadline {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("child exited before the commit point: {status}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if !receipt.exists() {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("child did not reach the commit point");
        }
        assert_eq!(std::fs::read_to_string(&receipt).unwrap(), "before-commit");
        child.kill().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(9));
        // PostgreSQL ends the killed session's transaction and its locks.
        let released = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let mut connection = db.connection().await;
            let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pg_stat_activity WHERE datname=current_database() AND pid<>pg_backend_pid()")
                .fetch_one(&mut connection)
                .await
                .unwrap();
            connection.close().await.unwrap();
            if sessions == 0 {
                break;
            }
            assert!(tokio::time::Instant::now() < released, "killed takeover session survived");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(source_state(&db).await, original, "partial takeover survived");
        // The same verified backup fingerprint still takes the database over.
        let report = takeover::take_over_postgres(db.options.clone(), &fingerprint, &TAKEOVER_QUEUES)
            .await
            .unwrap();
        assert_eq!(report["status"], "taken_over", "{report}");
        PostgresStorage::check(db.options.clone()).await.unwrap();
        db.remove().await;
    }

    #[test]
    fn released_version_8_bootstrap_keeps_its_checksum() {
        let hex: String = earlier_migration(8).unwrap().0.checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/postgres/0008_checksum.txt").trim());
    }

    #[test]
    fn released_step_files_keep_the_checksum_their_release_recorded() {
        // Release candidates 1 and 2 recorded this checksum for version 7.
        let hex: String = earlier_migration(7)
            .unwrap()
            .0
            .checksum
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(hex, include_str!("../../migrations/postgres/0007_checksum.txt").trim());
    }

    // Reconstruct each retained bootstrap and verify its original physical catalog.
    /// server#1486: the upgrade to 28 widens both stored durations without
    /// changing existing values, and the widened columns hold the start API's
    /// maximum.
    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL; run qualification_ explicitly"]
    async fn qualification_wide_workflow_deadline_upgrade_preserves_prior_values() {
        let db = Database::new().await;
        version_database(&db, 27).await;
        let mut connection = db.connection().await;
        sqlx::query("INSERT INTO workflow_instances(id,workflow_type,workflow_class,execution_timeout_seconds) VALUES ('old-instance','echo','echo',2147483647)")
            .execute(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO workflow_runs(id,workflow_instance_id,run_number,workflow_type,workflow_class,status,run_timeout_seconds,run_deadline_at) VALUES ('old-deadline','old-instance',1,'echo','echo','pending',2147483647,'2030-01-01 02:03:04.123456')")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 27);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let stored: (i64, i64, bool) = sqlx::query_as("SELECT i.execution_timeout_seconds,r.run_timeout_seconds,r.run_deadline_at='2030-01-01 02:03:04.123456' FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id WHERE r.id='old-deadline'")
            .fetch_one(&mut connection).await.unwrap();
        assert_eq!(stored, (2_147_483_647, 2_147_483_647, true));
        sqlx::query("UPDATE workflow_runs SET run_timeout_seconds=3153600000 WHERE id='old-deadline'")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        db.remove().await;
    }

    /// Server #1749: the upgrade from native 3.0.x/3.1.x (schema 8) retires
    /// their workflow poll receipts, which refused every workflow poll for up
    /// to an hour after the upgrade, and keeps every other cached row.
    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL; run qualification_ explicitly"]
    async fn qualification_version_8_upgrade_retires_former_workflow_poll_receipts() {
        let db = Database::new().await;
        version_database(&db, 8).await;
        let mut connection = db.connection().await;
        let hour = chrono::Utc::now().timestamp() + 3600;
        for key in ["dw-native-workflow-poll:6f2a0c1d9e8b7a6f5e4d3c2b1a090807", "dw-native-workflow-poll:00112233445566778899aabbccddeeff",
            "dw-native-workflow-poll-v2:kept", "dw-native-query-poll:kept", "unrelated:kept"] {
            sqlx::query("INSERT INTO dw_query_cache(\"key\",value,expiration) VALUES ($1,'{}',$2)")
                .bind(key).bind(hour).execute(&mut connection).await.unwrap();
        }
        connection.close().await.unwrap();
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 8);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let kept: Vec<String> = sqlx::query_scalar("SELECT \"key\" FROM dw_query_cache ORDER BY \"key\" COLLATE \"C\"")
            .fetch_all(&mut connection).await.unwrap();
        assert_eq!(kept, ["dw-native-query-poll:kept", "dw-native-workflow-poll-v2:kept", "unrelated:kept"]);
        let legacy: Option<i64> = sqlx::query_scalar(<sqlx::Postgres as super::super::backend::Backend>::WORKFLOW_POLL_LEGACY_ACTIVE)
            .bind(chrono::Utc::now().timestamp()).fetch_optional(&mut connection).await.unwrap();
        assert_eq!(legacy, None, "no former receipt can hold workflow polls after the upgrade");
        connection.close().await.unwrap();
        db.remove().await;
    }

    async fn version_database(db: &Database, version: i64) {
        let (earlier, earlier_catalog) = earlier_migration(version).unwrap();
        let mut connection = db.connection().await;
        let mut tx = connection.begin().await.unwrap();
        let mut migrator = Migrator::with_migrations(vec![earlier.clone()]);
        migrator.set_locking(false);
        migrator.run(&mut *tx).await.unwrap();
        let expected: Catalog = serde_json::from_str(earlier_catalog).unwrap();
        assert_eq!(catalog(&mut tx).await.unwrap(), expected);
        sqlx::query("INSERT INTO workflow_namespaces(name,description) VALUES ('kept',$1)")
            .bind(format!("seeded at version {version}"))
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        connection.close().await.unwrap();
    }

    fn upgrade_refused(result: Result<i64>, expected: &str) {
        match result {
            Err(super::super::RuntimeError::Refused { reason, .. }) => assert_eq!(reason, expected),
            Err(error) => panic!("unexpected upgrade error: {error}"),
            Ok(found) => panic!("upgrade accepted version {found}"),
        }
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_storage_binding_upgrade_preserves_unbound_objects_and_original_policy() {
        let db = Database::new().await;
        version_database(&db, 15).await;
        let mut connection = db.connection().await;
        sqlx::raw_sql("UPDATE workflow_namespaces SET external_payload_storage='{\"driver\":\"local\",\"enabled\":false,\"config\":{\"uri\":\"file:///original/root\"}}' WHERE name='kept';
INSERT INTO runtime_external_payloads(id,namespace,storage_uri,storage_uri_sha256,codec,sha256,size_bytes,upload_status) VALUES ('original','kept','file:///original/root/avro/aa/object','digest','avro','original-digest',17,'ready');")
            .execute(&mut connection).await.unwrap();
        // PostgreSQL's retained CHAR(64) digest includes padding on a raw
        // String decode. Compare the exact original representation across upgrade.
        let original: (String, String, i64) = sqlx::query_as("SELECT storage_uri,sha256,size_bytes FROM runtime_external_payloads WHERE id='original'").fetch_one(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_upgrade_required");
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 15);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let object: (String, String, i64, Option<String>) = sqlx::query_as("SELECT storage_uri,sha256,size_bytes,storage_binding FROM runtime_external_payloads WHERE id='original'").fetch_one(&mut connection).await.unwrap();
        assert_eq!(object, (original.0, original.1, original.2, None));
        let namespace: (sqlx::types::Json<Value>, i64) = sqlx::query_as("SELECT external_payload_storage,external_payload_storage_generation FROM workflow_namespaces WHERE name='kept'").fetch_one(&mut connection).await.unwrap();
        assert_eq!(namespace.0.0, serde_json::json!({"driver":"local","enabled":false,"config":{"uri":"file:///original/root"}}));
        assert_eq!(namespace.1, 0);
        connection.close().await.unwrap();
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), VERSION);
        db.remove().await;
    }

    #[test]
    fn version_13_bootstrap_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(13).unwrap().0.checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/postgres/0013_checksum.txt").trim());
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_version_13_command_intents_upgrade_preserves_rows() {
        let db = Database::new().await;
        version_database(&db, 13).await;
        let mut connection = db.connection().await;
        sqlx::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,command_type,source,status,request_id) VALUES ('legacy-signal','legacy-workflow','legacy-run','signal','control_plane','accepted','RawSignalKey'),('legacy-update','legacy-workflow','legacy-run','update','control_plane','accepted','RawUpdateKey')")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_upgrade_required");
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 13);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let kept: String = sqlx::query_scalar("SELECT description FROM workflow_namespaces WHERE name='kept'").fetch_one(&mut connection).await.unwrap();
        assert_eq!(kept, "seeded at version 13");
        let keys: Vec<(String, String, String)> = sqlx::query_as("SELECT command_type,request_id,workflow_run_id FROM workflow_commands WHERE workflow_instance_id='legacy-workflow' ORDER BY command_type")
            .fetch_all(&mut connection).await.unwrap();
        assert_eq!(keys, vec![("signal".into(),"RawSignalKey".into(),"legacy-run".into()),("update".into(),"RawUpdateKey".into(),"legacy-run".into())]);
        let intents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_command_intents").fetch_one(&mut connection).await.unwrap();
        assert_eq!(intents, 0);
        sqlx::query("ALTER TABLE dw_command_intents ADD COLUMN extra text").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_catalog_mismatch");
        db.remove().await;
    }

    #[test]
    fn version_12_bootstrap_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(12).unwrap().0.checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/postgres/0012_checksum.txt").trim());
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_version_12_task_queue_pauses_upgrade_preserves_rows() {
        let db = Database::new().await;
        version_database(&db, 12).await;
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_upgrade_required");
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 12);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let kept: String = sqlx::query_scalar("SELECT description FROM workflow_namespaces WHERE name='kept'").fetch_one(&mut connection).await.unwrap();
        assert_eq!(kept, "seeded at version 12");
        let paused: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_task_queue_pauses").fetch_one(&mut connection).await.unwrap();
        assert_eq!(paused, 0);
        sqlx::query("ALTER TABLE dw_task_queue_pauses ADD COLUMN extra text").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_catalog_mismatch");
        db.remove().await;
    }

    #[test]
    fn version_11_bootstrap_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(11).unwrap().0.checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/postgres/0011_checksum.txt").trim());
    }

    #[test]
    fn version_10_bootstrap_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(10).unwrap().0.checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/postgres/0010_checksum.txt").trim());
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_version_11_run_command_contracts_upgrade_preserves_rows() {
        let db = Database::new().await;
        version_database(&db, 11).await;
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_upgrade_required");
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 11);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let kept: String = sqlx::query_scalar("SELECT description FROM workflow_namespaces WHERE name='kept'").fetch_one(&mut connection).await.unwrap();
        assert_eq!(kept, "seeded at version 11");
        let bound: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_run_command_contracts").fetch_one(&mut connection).await.unwrap();
        assert_eq!(bound, 0);
        sqlx::query("DROP INDEX dw_run_command_contracts_namespace").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_catalog_mismatch");
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_version_10_scoped_index_upgrade_is_atomic_and_preserves_rows() {
        let db = Database::new().await;
        version_database(&db, 10).await;
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_upgrade_required");
        let mut connection = db.connection().await;
        let before = catalog(&mut connection).await.unwrap();
        let mut tx = connection.begin().await.unwrap();
        assert_eq!(upgrade_marked(&mut tx).await.unwrap(),10);
        tx.rollback().await.unwrap();
        assert_eq!(catalog(&mut connection).await.unwrap(),before);
        connection.close().await.unwrap();
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(),10);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let kept: String = sqlx::query_scalar("SELECT description FROM workflow_namespaces WHERE name='kept'").fetch_one(&mut connection).await.unwrap();
        assert_eq!(kept,"seeded at version 10");
        sqlx::query("DROP INDEX dw_workflow_tasks_scoped_dispatch").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        refused(PostgresStorage::open(db.options.clone()).await,"native_schema_catalog_mismatch");
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_version_10_upgrade_refuses_a_wrong_prefix_index() {
        let db = Database::new().await;
        version_database(&db, 10).await;
        let mut connection = db.connection().await;
        sqlx::query("CREATE INDEX dw_workflow_tasks_scoped_dispatch ON workflow_tasks(queue,status,priority,available_at,id)")
            .execute(&mut connection).await.unwrap();
        let before = catalog(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        upgrade_refused(PostgresStorage::upgrade(db.options.clone()).await,"native_schema_catalog_mismatch");
        let mut connection = db.connection().await;
        assert_eq!(catalog(&mut connection).await.unwrap(),before);
        let version: i64 = sqlx::query_scalar("SELECT version FROM dw_server_schema WHERE engine='rust-development'")
            .fetch_one(&mut connection).await.unwrap();
        assert_eq!(version,10);
        connection.close().await.unwrap();
        db.remove().await;
    }

    #[test]
    fn version_9_bootstrap_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(9).unwrap().0.checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/postgres/0009_checksum.txt").trim());
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_version_9_expiry_indexes_preserve_rows_and_exact_catalog() {
        let db = Database::new().await;
        version_database(&db, 9).await;
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 9);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let kept: String = sqlx::query_scalar("SELECT description FROM workflow_namespaces WHERE name='kept'").fetch_one(&mut connection).await.unwrap();
        assert_eq!(kept, "seeded at version 9");
        sqlx::query("DROP INDEX dw_poll_receipts_expiration").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_catalog_mismatch");
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_version_8_ready_origin_upgrade_has_no_backfill() {
        let db=Database::new().await;
        version_database(&db, 8).await;
        let mut connection=db.connection().await;
        sqlx::raw_sql("INSERT INTO workflow_instances(id,workflow_class,workflow_type,namespace) VALUES ('legacy-instance','Legacy','legacy','default');
INSERT INTO workflow_runs(id,workflow_instance_id,run_number,workflow_class,workflow_type,namespace,status) VALUES ('legacy-run','legacy-instance',1,'Legacy','legacy','default','pending');
INSERT INTO workflow_tasks(id,workflow_run_id,task_type,status,namespace,available_at,created_at) VALUES ('legacy-task','legacy-run','workflow','ready','default','2026-01-01 00:00:00','2026-01-01 00:00:00');").execute(&mut connection).await.unwrap();
        let mut tx=connection.begin().await.unwrap();
        assert_eq!(upgrade_marked(&mut tx).await.unwrap(),8);
        tx.commit().await.unwrap();
        let count:i64=sqlx::query_scalar("SELECT COUNT(*) FROM workflow_tasks WHERE id='legacy-task' AND status='ready' AND ready_origin_at IS NULL").fetch_one(&mut connection).await.unwrap();
        assert_eq!(count,1);
        verify(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_workflow_turn_storage_upgrade_keeps_legacy_runs_untracked() {
        let db = Database::new().await;
        version_database(&db, 22).await;
        let mut connection = db.connection().await;
        sqlx::query("INSERT INTO workflow_runs(id,workflow_instance_id,run_number,workflow_class,workflow_type,namespace,status) VALUES ('legacy','example',1,'Fixture','fixture','default','running')")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();

        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 22);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let counts: (i64, i64, i64) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM workflow_runs WHERE id='legacy'),(SELECT COUNT(*) FROM dw_workflow_turns),(SELECT COUNT(*) FROM dw_workflow_turn_inputs)")
            .fetch_one(&mut connection).await.unwrap();
        assert_eq!(counts, (1, 0, 0));
        connection.close().await.unwrap();
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_schema_upgrade_moves_version_7_to_the_current_schema() {
        let db = Database::new().await;
        version_database(&db, 7).await;
        refused(PostgresStorage::open(db.options.clone()).await, "native_schema_upgrade_required");
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), 7);
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let storage = PostgresStorage::open(db.options.clone()).await.unwrap();
        storage.close().await;
        let mut connection = db.connection().await;
        let kept: String = sqlx::query_scalar("SELECT description FROM workflow_namespaces WHERE name='kept'")
            .fetch_one(&mut connection)
            .await
            .unwrap();
        assert_eq!(kept, "seeded at version 7");
        connection.close().await.unwrap();
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), VERSION);
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_schema_upgrade_refuses_without_writing_what_it_cannot_recognise() {
        for (mutation, reason) in [
            ("ALTER TABLE workflow_namespaces ADD COLUMN unexpected text", "native_schema_catalog_mismatch"),
            ("UPDATE _sqlx_migrations SET checksum=decode('00','hex')", "native_migration_history_mismatch"),
            ("UPDATE dw_server_schema SET version=99", "native_schema_newer_than_binary"),
            ("UPDATE dw_server_schema SET version=5", "unsupported_rust_schema"),
        ] {
            let db = Database::new().await;
            version_database(&db, 7).await;
            let mut connection = db.connection().await;
            sqlx::raw_sql(mutation.into_sql_str()).execute(&mut connection).await.unwrap();
            upgrade_refused(PostgresStorage::upgrade(db.options.clone()).await, reason);
            let added: bool = sqlx::query_scalar("SELECT to_regclass('public.dw_external_payload_deletions') IS NOT NULL")
                .fetch_one(&mut connection)
                .await
                .unwrap();
            assert!(!added, "{mutation}");
            connection.close().await.unwrap();
            db.remove().await;
        }
        let empty = Database::new().await;
        upgrade_refused(PostgresStorage::upgrade(empty.options.clone()).await, "native_schema_not_initialized");
        empty.remove().await;
    }
}
