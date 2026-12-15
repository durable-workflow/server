//! Native-owned bootstrap of the complete frozen PHP SQLite schema.
//! PHP takeover and the old abbreviated development schema remain refused.
use axum::http::StatusCode;
use sqlx::{
    Connection, SqlSafeStr, SqliteConnection,
    migrate::{Migration, MigrationType, Migrator},
    sqlite::SqliteConnectOptions,
};
use std::sync::OnceLock;
use tokio::sync::OnceCell;

use super::{Result, refuse};

pub(super) const VERSION: i64 = 29;

fn migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v28_migrator().iter().next().expect("retained SQLite migration");
        let step = step(previous.version).expect("run summary outbox step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and the run summary outbox", previous.description);
        Migrator::with_migrations(vec![Migration::new(
            VERSION, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )])
    })
}

fn retained_v28_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v27_migrator().iter().next().expect("retained SQLite migration");
        let step = step(previous.version).expect("Waterline sessions step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and Waterline sessions", previous.description);
        Migrator::with_migrations(vec![Migration::new(
            28, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )])
    })
}

fn retained_v27_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v26_migrator().iter().next().expect("retained SQLite migration");
        let step = step(previous.version).expect("namespace workflow deadline limits step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and namespace workflow deadline limits", previous.description);
        Migrator::with_migrations(vec![Migration::new(
            27, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )])
    })
}

fn retained_v26_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v25_migrator().iter().next().expect("retained SQLite migration");
        let step = step(previous.version).expect("SDK behavior flag activation lookup step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and SDK behavior flag activations", previous.description);
        Migrator::with_migrations(vec![Migration::new(
            26, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )])
    })
}

fn retained_v25_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v24_migrator().iter().next().expect("retained SQLite migration");
        let step = step(previous.version).expect("group input requirements step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and grouped input requirements", previous.description);
        Migrator::with_migrations(vec![Migration::new(
            25, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )])
    })
}

fn retained_v24_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v23_migrator().iter().next().expect("retained SQLite migration");
        let step = step(previous.version).expect("command trace parents step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and private command trace parents", previous.description);
        Migrator::with_migrations(vec![Migration::new(
            24, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )])
    })
}

fn retained_v23_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v22_migrator().iter().next().expect("released SQLite migration");
        let step = step(previous.version).expect("run trace origins step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and private run trace origins", previous.description);
        Migrator::with_migrations(vec![Migration::new(
            23, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )])
    })
}

fn retained_v22_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let previous = retained_v21_migrator().iter().next().expect("released SQLite migration");
        let step = step(previous.version).expect("workflow turns step");
        let sql = format!("{}\n{step}", previous.sql.as_ref());
        let description = format!("{} and workflow turns", previous.description);
        Migrator::with_migrations(vec![Migration::new(
            22, description.into(), MigrationType::Simple, sqlx::AssertSqlSafe(sql).into_sql_str(), false,
        )])
    })
}

fn retained_v21_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        Migrator::with_migrations(vec![Migration::new(
            21,
            "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings and child supervisions across continue-as-new and maintenance scan indexes and workflow task lease loss and child summary checkpoints and same-run fence index and namespace activity defaults".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0011_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0012_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0013_command_intents.sql"), "\n", include_str!("../../migrations/sqlite/0014_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/sqlite/0015_external_storage_bindings.sql"), "\n", include_str!("../../migrations/sqlite/0016_child_supervisions.sql"), "\n", include_str!("../../migrations/sqlite/0017_maintenance_scan_indexes.sql"), "\n", include_str!("../../migrations/sqlite/0018_workflow_task_lease_loss.sql"), "\n", include_str!("../../migrations/sqlite/0019_child_summary_checkpoints.sql"), "\n", include_str!("../../migrations/sqlite/0020_same_run_fence_index.sql"), "\n", include_str!("../../migrations/sqlite/0021_namespace_activity_defaults.sql")
            )
            .into_sql_str(),
            false,
        )])
    })
}

// Preserve the released schema-20 bootstrap byte for byte.
fn retained_v20_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        Migrator::with_migrations(vec![Migration::new(
            20,
            "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings and child supervisions across continue-as-new and maintenance scan indexes and workflow task lease loss and child summary checkpoints and same-run fence index".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0011_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0012_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0013_command_intents.sql"), "\n", include_str!("../../migrations/sqlite/0014_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/sqlite/0015_external_storage_bindings.sql"), "\n", include_str!("../../migrations/sqlite/0016_child_supervisions.sql"), "\n", include_str!("../../migrations/sqlite/0017_maintenance_scan_indexes.sql"), "\n", include_str!("../../migrations/sqlite/0018_workflow_task_lease_loss.sql"), "\n", include_str!("../../migrations/sqlite/0019_child_summary_checkpoints.sql"), "\n", include_str!("../../migrations/sqlite/0020_same_run_fence_index.sql")
            )
            .into_sql_str(),
            false,
        )])
    })
}

// Retain the released schema-19 bootstrap and checksum (3.29.0).
fn retained_v19_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        Migrator::with_migrations(vec![Migration::new(
            19,
            "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings and child supervisions across continue-as-new and maintenance scan indexes and workflow task lease loss and child summary checkpoints".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0011_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0012_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0013_command_intents.sql"), "\n", include_str!("../../migrations/sqlite/0014_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/sqlite/0015_external_storage_bindings.sql"), "\n", include_str!("../../migrations/sqlite/0016_child_supervisions.sql"), "\n", include_str!("../../migrations/sqlite/0017_maintenance_scan_indexes.sql"), "\n", include_str!("../../migrations/sqlite/0018_workflow_task_lease_loss.sql"), "\n", include_str!("../../migrations/sqlite/0019_child_summary_checkpoints.sql")
            )
            .into_sql_str(),
            false,
        )])
    })
}

// Preserve the previously accepted schema and migration checksum.
fn retained_v18_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        Migrator::with_migrations(vec![Migration::new(
            18,
            "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings and child supervisions across continue-as-new and maintenance scan indexes and workflow task lease loss".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0011_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0012_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0013_command_intents.sql"), "\n", include_str!("../../migrations/sqlite/0014_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/sqlite/0015_external_storage_bindings.sql"), "\n", include_str!("../../migrations/sqlite/0016_child_supervisions.sql"), "\n", include_str!("../../migrations/sqlite/0017_maintenance_scan_indexes.sql"), "\n", include_str!("../../migrations/sqlite/0018_workflow_task_lease_loss.sql")
            )
            .into_sql_str(),
            false,
        )])
    })
}

// Retain the released bootstrap for the schema immediately before lease loss tracking.
fn retained_v17_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        Migrator::with_migrations(vec![Migration::new(
            17,
            "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings and child supervisions across continue-as-new and maintenance scan indexes".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0011_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0012_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0013_command_intents.sql"), "\n", include_str!("../../migrations/sqlite/0014_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/sqlite/0015_external_storage_bindings.sql"), "\n", include_str!("../../migrations/sqlite/0016_child_supervisions.sql"), "\n", include_str!("../../migrations/sqlite/0017_maintenance_scan_indexes.sql")
            )
            .into_sql_str(),
            false,
        )])
    })
}

// Retain the exact released schema-16 bootstrap and checksum.
fn retained_v16_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        Migrator::with_migrations(vec![Migration::new(
            16,
            "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings and child supervisions across continue-as-new".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0011_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0012_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0013_command_intents.sql"), "\n", include_str!("../../migrations/sqlite/0014_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/sqlite/0015_external_storage_bindings.sql"), "\n", include_str!("../../migrations/sqlite/0016_child_supervisions.sql")
            )
            .into_sql_str(),
            false,
        )])
    })
}

// Retain the exact released schema-15 bootstrap and checksum.
fn retained_v15_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        Migrator::with_migrations(vec![Migration::new(
            15,
            "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries and immutable external storage bindings".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0011_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0012_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0013_command_intents.sql"), "\n", include_str!("../../migrations/sqlite/0014_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/sqlite/0015_external_storage_bindings.sql")
            )
            .into_sql_str(),
            false,
        )])
    })
}

// Retain the exact released schema-14 bootstrap and checksum.
fn retained_v14_migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        Migrator::with_migrations(vec![Migration::new(
            14,
            "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and bound run command contracts and task queue activity dispatch pauses and keyed command intents and bounded schedule dispatch summaries".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0011_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0012_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0013_command_intents.sql"), "\n", include_str!("../../migrations/sqlite/0014_schedule_dispatch_summary.sql")
            )
            .into_sql_str(),
            false,
        )])
    })
}

/// The cumulative bootstrap an earlier native version recorded, byte for
/// byte, so `schema-upgrade` recognises that version by its checksum. The
/// step files themselves never change once released.
fn earlier_migration(version: i64) -> Option<&'static Migration> {
    static V7: OnceLock<Migration> = OnceLock::new();
    static V8: OnceLock<Migration> = OnceLock::new();
    static V9: OnceLock<Migration> = OnceLock::new();
    static V10: OnceLock<Migration> = OnceLock::new();
    static V11: OnceLock<Migration> = OnceLock::new();
    static V12: OnceLock<Migration> = OnceLock::new();
    static V13: OnceLock<Migration> = OnceLock::new();
    match version {
        28 => retained_v28_migrator().iter().next(),
        27 => retained_v27_migrator().iter().next(),
        26 => retained_v26_migrator().iter().next(),
        25 => retained_v25_migrator().iter().next(),
        24 => retained_v24_migrator().iter().next(),
        23 => retained_v23_migrator().iter().next(),
        22 => retained_v22_migrator().iter().next(),
        21 => retained_v21_migrator().iter().next(),
        20 => retained_v20_migrator().iter().next(),
        19 => retained_v19_migrator().iter().next(),
        18 => retained_v18_migrator().iter().next(),
        17 => retained_v17_migrator().iter().next(),
        16 => retained_v16_migrator().iter().next(),
        15 => retained_v15_migrator().iter().next(),
        14 => retained_v14_migrator().iter().next(),
        13 => Some(V13.get_or_init(|| Migration::new(
            13,
            "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and bound run command contracts and task queue activity dispatch pauses and keyed command intents".into(),
            MigrationType::Simple,
            concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0011_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0012_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0013_command_intents.sql")
            )
            .into_sql_str(),
            false,
        ))),

        12 => Some(
            V12.get_or_init(|| Migration::new(
                12,
                "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and bound run command contracts and task queue activity dispatch pauses".into(),
                MigrationType::Simple,
                concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0011_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0012_task_queue_pauses.sql")
            ).into_sql_str(),
                false,
            ))
        ),
        11 => Some(
            V11.get_or_init(|| Migration::new(
                11,
                "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes and bound run command contracts".into(),
                MigrationType::Simple,
                concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0011_run_command_contracts.sql")
            ).into_sql_str(),
                false,
            ))
        ),
        10 => Some(
            V10.get_or_init(|| Migration::new(
                10,
                "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins and poll expiry indexes".into(),
                MigrationType::Simple,
                concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql")
            ).into_sql_str(),
                false,
            ))
        ),
        9 => Some(
            V9.get_or_init(|| Migration::new(
                9,
                "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions and task ready origins".into(),
                MigrationType::Simple,
                concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql")
            ).into_sql_str(),
                false,
            ))
        ),
        8 => Some(
            V8.get_or_init(|| Migration::new(
                8,
                "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines, service admission counters and committed external payload deletions".into(),
                MigrationType::Simple,
                concat!(
                include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql")
            ).into_sql_str(),
                false,
            )),
        ),

        7 => Some(V7.get_or_init(|| {
            Migration::new(
                7,
                "full frozen PHP schema, native worker incarnations, session holders, stream reclaim deadlines, service call deadlines and service admission counters".into(),
                MigrationType::Simple,
                concat!(
                    include_str!("../../migrations/sqlite/0003_full_schema.sql"),
                    "\n",
                    include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
                    "\n",
                    include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                    "\n",
                    include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                    "\n",
                    include_str!("../../migrations/sqlite/0007_service_calls.sql")
                )
                .into_sql_str(),
                false,
            )
        })),
        _ => None,
    }
}

/// The step file that moves a native database from `version` to the next.
/// Each ends by moving the ownership marker to its own version.
fn step(version: i64) -> Option<&'static str> {
    match version {
        28 => Some(include_str!("../../migrations/sqlite/0029_run_summary_outbox.sql")),
        27 => Some(include_str!("../../migrations/sqlite/0028_waterline_sessions.sql")),
        26 => Some(include_str!("../../migrations/sqlite/0027_namespace_workflow_deadline_limits.sql")),
        25 => Some(include_str!("../../migrations/sqlite/0026_sdk_behavior_flag_activations.sql")),
        24 => Some(include_str!("../../migrations/sqlite/0025_group_input_requirements.sql")),
        23 => Some(include_str!("../../migrations/sqlite/0024_command_trace_parents.sql")),
        22 => Some(include_str!("../../migrations/sqlite/0023_run_trace_origins.sql")),
        21 => Some(include_str!("../../migrations/sqlite/0022_workflow_turns.sql")),
        20 => Some(include_str!("../../migrations/sqlite/0021_namespace_activity_defaults.sql")),
        19 => Some(include_str!("../../migrations/sqlite/0020_same_run_fence_index.sql")),
        18 => Some(include_str!("../../migrations/sqlite/0019_child_summary_checkpoints.sql")),
        17 => Some(include_str!("../../migrations/sqlite/0018_workflow_task_lease_loss.sql")),
        16 => Some(include_str!("../../migrations/sqlite/0017_maintenance_scan_indexes.sql")),
        15 => Some(include_str!("../../migrations/sqlite/0016_child_supervisions.sql")),
        14 => Some(include_str!("../../migrations/sqlite/0015_external_storage_bindings.sql")),
        7 => Some(include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql")),
        8 => Some(include_str!("../../migrations/sqlite/0009_task_ready_origin.sql")),
        9 => Some(include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql")),
        10 => Some(include_str!("../../migrations/sqlite/0011_run_command_contracts.sql")),
        11 => Some(include_str!("../../migrations/sqlite/0012_task_queue_pauses.sql")),
        12 => Some(include_str!("../../migrations/sqlite/0013_command_intents.sql")),
        13 => Some(include_str!("../../migrations/sqlite/0014_schedule_dispatch_summary.sql")),
        _ => None,
    }
}

async fn earlier_catalog(migration: &'static Migration) -> Result<Catalog> {
    let mut reference =
        SqliteConnection::connect_with(&SqliteConnectOptions::new().in_memory(true)).await?;
    let result = async {
        Migrator::with_migrations(vec![migration.clone()])
            .run(&mut reference)
            .await?;
        catalog(&mut reference).await
    }
    .await;
    reference.close().await?;
    result
}

/// Recognises a native database without changing it: `None` for this
/// version, verified; the earlier version and its recorded migration for one
/// `upgrade` can move, after checking that version's marker, ledger and
/// catalog exactly. Anything else is refused.
pub(super) async fn recognise(connection: &mut SqliteConnection) -> Result<Option<(i64, &'static Migration)>> {
    use super::schema_upgrade::{DEVELOPMENT_ENGINE, marker_refusal};
    let markers: Vec<(String, i64)> = sqlx::query_as("SELECT engine,version FROM dw_server_schema")
        .fetch_all(&mut *connection)
        .await?;
    let [(engine, from)] = markers.as_slice() else {
        return Err(refuse(StatusCode::CONFLICT, "unsupported_rust_schema"));
    };
    let from = *from;
    if engine == DEVELOPMENT_ENGINE && from == VERSION {
        verify(connection).await?;
        return Ok(None);
    }
    let Some(earlier) = earlier_migration(from).filter(|_| engine == DEVELOPMENT_ENGINE) else {
        return Err(marker_refusal(engine, from, VERSION));
    };
    let applied: Vec<(i64, bool, Vec<u8>)> =
        sqlx::query_as("SELECT version,success,checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&mut *connection)
            .await?;
    if applied != [(from, true, earlier.checksum.to_vec())] {
        return Err(refuse(
            StatusCode::CONFLICT,
            "native_migration_history_mismatch",
        ));
    }
    if catalog(connection).await? != earlier_catalog(earlier).await? {
        return Err(refuse(
            StatusCode::CONFLICT,
            "native_schema_catalog_mismatch",
        ));
    }
    Ok(Some((from, earlier)))
}

/// Move a native database from an earlier version to this one. The caller
/// holds `BEGIN IMMEDIATE`, so the recheck, the steps, the recorded
/// migration and the marker commit together or not at all. Returns the
/// version found.
pub(super) async fn upgrade(connection: &mut SqliteConnection) -> Result<i64> {
    let Some((from, _)) = recognise(connection).await? else {
        return Ok(VERSION);
    };
    for version in from..VERSION {
        let sql = step(version).ok_or(refuse(StatusCode::CONFLICT, "unsupported_rust_schema"))?;
        sqlx::raw_sql(sql).execute(&mut *connection).await?;
    }
    sqlx::query(super::schema_upgrade::RETIRE_LEGACY_WORKFLOW_POLLS).execute(&mut *connection).await?;
    let migration = self::migration();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version=$1")
        .bind(from)
        .execute(&mut *connection)
        .await?;
    sqlx::query("INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time) VALUES ($1,$2,TRUE,$3,0)")
        .bind(migration.version)
        .bind(migration.description.as_ref())
        .bind(migration.checksum.as_ref())
        .execute(&mut *connection)
        .await?;
    verify(connection).await?;
    Ok(from)
}

/// The native relations, indexes and ownership marker that a fresh
/// bootstrap adds after the frozen PHP layout. Takeover applies them to a
/// converted PHP database instead of running the whole migration.
pub(super) fn native_relations_sql() -> Result<String> {
    super::upgrade::native_relations(
        include_str!("../../migrations/sqlite/0003_full_schema.sql"),
        "CREATE TABLE dw_server_schema ",
        concat!(
            include_str!("../../migrations/sqlite/0004_worker_incarnations.sql"),
            "\n",
            include_str!("../../migrations/sqlite/0005_worker_session_holders.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0006_stream_reclaims.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0007_service_calls.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0008_external_payload_deletions.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0009_task_ready_origin.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0010_poll_expiry_indexes.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0011_run_command_contracts.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0012_task_queue_pauses.sql"),
                "\n",
                include_str!("../../migrations/sqlite/0013_command_intents.sql"), "\n", include_str!("../../migrations/sqlite/0014_schedule_dispatch_summary.sql"), "\n", include_str!("../../migrations/sqlite/0015_external_storage_bindings.sql"), "\n", include_str!("../../migrations/sqlite/0016_child_supervisions.sql"), "\n", include_str!("../../migrations/sqlite/0017_maintenance_scan_indexes.sql"), "\n", include_str!("../../migrations/sqlite/0018_workflow_task_lease_loss.sql"), "\n", include_str!("../../migrations/sqlite/0019_child_summary_checkpoints.sql"), "\n", include_str!("../../migrations/sqlite/0020_same_run_fence_index.sql"), "\n", include_str!("../../migrations/sqlite/0021_namespace_activity_defaults.sql"), "\n", include_str!("../../migrations/sqlite/0022_workflow_turns.sql"),
                "\n", include_str!("../../migrations/sqlite/0023_run_trace_origins.sql"),
                "\n", include_str!("../../migrations/sqlite/0024_command_trace_parents.sql"),
                "\n", include_str!("../../migrations/sqlite/0025_group_input_requirements.sql"),
                "\n", include_str!("../../migrations/sqlite/0026_sdk_behavior_flag_activations.sql"),
                "\n", include_str!("../../migrations/sqlite/0027_namespace_workflow_deadline_limits.sql"),
                "\n", include_str!("../../migrations/sqlite/0028_waterline_sessions.sql"),
                "\n", include_str!("../../migrations/sqlite/0029_run_summary_outbox.sql")
        ),
    )
}

/// The single native migration, which a takeover records as applied once
/// conversion has produced its schema.
pub(super) fn migration() -> &'static Migration {
    migrator().iter().next().expect("one native SQLite migration")
}

type Catalog = Vec<(String, String, String, String)>;
static EXPECTED: OnceCell<Catalog> = OnceCell::const_new();

async fn catalog(connection: &mut SqliteConnection) -> Result<Catalog> {
    Ok(sqlx::query_as("SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE sql IS NOT NULL AND name NOT GLOB 'sqlite_*' ORDER BY type,name")
        .fetch_all(connection).await?)
}

async fn expected_catalog() -> Result<&'static Catalog> {
    EXPECTED
        .get_or_try_init(|| async {
            // SQLite itself interprets the frozen DDL; do not invent a SQL parser.
            // This isolated in-memory catalog is built once per process on SQLx's
            // connection worker, away from the Tokio request executor.
            let mut reference =
                SqliteConnection::connect_with(&SqliteConnectOptions::new().in_memory(true))
                    .await?;
            migrator().run(&mut reference).await?;
            let rows = catalog(&mut reference).await?;
            reference.close().await?;
            Ok::<_, super::RuntimeError>(rows)
        })
        .await
}

async fn verify_catalog(connection: &mut SqliteConnection) -> Result<()> {
    let expected = expected_catalog().await?;
    if &catalog(connection).await? != expected {
        return Err(refuse(
            StatusCode::CONFLICT,
            "native_schema_catalog_mismatch",
        ));
    }
    Ok(())
}

pub(super) async fn php_source_catalog(connection: &mut SqliteConnection) -> Result<(Catalog, &'static str)> {
    let owned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='dw_server_schema' COLLATE NOCASE)",
    )
    .fetch_one(&mut *connection)
    .await?;
    if owned {
        return Err(refuse(StatusCode::CONFLICT, "upgrade_source_already_owned"));
    }
    // The PHP reference predates this native-only column.
    let expected: Catalog = earlier_catalog(earlier_migration(8).expect("released v8 schema"))
        .await?
        .iter()
        .filter(|(_, name, table, _)| {
            !super::upgrade::native_relation(table) && name != "dw_workflow_tasks_poll"
        })
        .cloned()
        .collect();
    let actual = catalog(connection).await?;
    let layout = super::upgrade::source_layout(
        &actual,
        expected,
        [
            include_str!("../../upgrade/php-2.8.0/sqlite.json"),
            include_str!("../../upgrade/php-2.9.7/sqlite.json"),
            include_str!("../../upgrade/php-2.11.1/sqlite.json"),
            include_str!("../../upgrade/php-2.11.1-from-2.9.7/sqlite.json"),
            include_str!("../../upgrade/php-2.11.3/sqlite.json"),
            include_str!("../../upgrade/php-2.11.3-from-2.9.7/sqlite.json"),
            include_str!("../../upgrade/php-2.11.8/sqlite.json"),
            include_str!("../../upgrade/php-2.11.8-from-2.9.7/sqlite.json"),
        ],
        |row| (row.0.clone(), row.1.clone()),
    )?;
    Ok((actual, layout))
}

pub(super) async fn verify(connection: &mut SqliteConnection) -> Result<()> {
    let markers: Vec<(String, i64)> = sqlx::query_as("SELECT engine,version FROM dw_server_schema")
        .fetch_all(&mut *connection)
        .await?;
    if markers != [("rust-development".to_owned(), VERSION)] {
        return Err(match markers.as_slice() {
            [(engine, version)] => super::schema_upgrade::marker_refusal(engine, *version, VERSION),
            _ => refuse(StatusCode::CONFLICT, "unsupported_rust_schema"),
        });
    }
    verify_history(connection).await?;
    verify_catalog(connection).await?;
    Ok(())
}

pub(super) async fn verify_history(connection: &mut SqliteConnection) -> Result<()> {
    let applied: Vec<(i64, bool, Vec<u8>)> =
        sqlx::query_as("SELECT version,success,checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&mut *connection)
            .await?;
    let migrations = migrator();
    if applied.len() != 1
        || applied[0].0 != VERSION
        || !applied[0].1
        || applied[0].2.as_slice() != migrations.iter().next().unwrap().checksum.as_ref()
    {
        return Err(refuse(
            StatusCode::CONFLICT,
            "native_migration_history_mismatch",
        ));
    }
    Ok(())
}

pub(super) async fn bootstrap(connection: &mut SqliteConnection) -> Result<()> {
    // The caller holds BEGIN IMMEDIATE. SQLx's schema and migration ledger
    // are committed with the ownership marker in that one outer transaction.
    // A killed initial bootstrap leaves an empty database, not PHP-shaped
    // tables without ownership or a partially acknowledged migration.
    migrator().run(connection).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    /// server#1486: SQLite already stores the start API's full range, so a
    /// current database keeps an above-2038 deadline through schema-upgrade.
    #[tokio::test]
    async fn current_sqlite_keeps_wide_workflow_deadlines_through_schema_upgrade() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deadline-current.sqlite");
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT INTO workflow_runs(id,workflow_instance_id,run_number,workflow_type,workflow_class,status,run_timeout_seconds,run_deadline_at) VALUES ('old-deadline','old-instance',1,'echo','echo','pending',3153600000,'2126-01-01 00:00:00')")
            .execute(&pool).await.unwrap();
        pool.close().await;
        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["status"], "current");
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let value: (i64, String) = sqlx::query_as("SELECT run_timeout_seconds,run_deadline_at FROM workflow_runs WHERE id='old-deadline'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(value, (3_153_600_000, "2126-01-01 00:00:00".into()));
        pool.close().await;
    }


    #[test]
    fn run_fence_predecessor_keeps_its_released_checksum() {
        let hex: String = earlier_migration(19).unwrap().checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/sqlite/0019_checksum.txt").trim());
        assert!(!earlier_migration(19).unwrap().sql.as_ref().contains("dw_workflow_tasks_run_fence"));
        let sql: &str = migrator().iter().next().unwrap().sql.as_ref();
        assert_eq!(sql.matches("CREATE INDEX dw_workflow_tasks_run_fence ON workflow_tasks (workflow_run_id, task_type, status);").count(), 1);
    }

    #[tokio::test]
    async fn workflow_turn_storage_upgrade_keeps_legacy_runs_untracked() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v21.sqlite");
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new().filename(&path).create_if_missing(true),
        ).await.unwrap();
        retained_v21_migrator().run(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO workflow_runs(id,workflow_instance_id,run_number,workflow_class,workflow_type,namespace,status) VALUES ('legacy','example',1,'Fixture','fixture','default','running')")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();

        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"], 21);
        assert_eq!(report["schema_version"], VERSION);
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let counts: (i64, i64, i64) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM workflow_runs WHERE id='legacy'),(SELECT COUNT(*) FROM dw_workflow_turns),(SELECT COUNT(*) FROM dw_workflow_turn_inputs)")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(counts, (1, 0, 0));
        pool.close().await;
    }

    #[tokio::test]
    async fn namespace_timeout_upgrade_leaves_existing_activity_policy_unset() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v20-timeout.sqlite");
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new().filename(&path).create_if_missing(true),
        ).await.unwrap();
        retained_v20_migrator().run(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO activity_executions(id,workflow_run_id,sequence,activity_class,activity_type,status) VALUES ('existing-activity','old-run',1,'activity','activity','pending')")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();

        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"], 20);
        assert_eq!(report["schema_version"], VERSION);
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let existing: (Option<String>, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT retry_policy,activity_options,close_deadline_at FROM activity_executions WHERE id='existing-activity'",
        ).fetch_one(&pool).await.unwrap();
        assert_eq!(existing, (None, None, None));
        let overrides: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_namespace_activity_defaults").fetch_one(&pool).await.unwrap();
        assert_eq!(overrides, 0);
        pool.close().await;
    }

    #[tokio::test]
    async fn version_19_upgrade_adds_the_run_fence_index_and_keeps_tasks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v19.sqlite");
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new().filename(&path).create_if_missing(true),
        )
        .await
        .unwrap();
        retained_v19_migrator().run(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO workflow_tasks(id,workflow_run_id,task_type,status,attempt_count) VALUES ('kept-task','run','workflow','leased',3)")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_upgrade_required");

        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"], 19);
        assert_eq!(report["schema_version"], VERSION);
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let kept: (String, i64) = sqlx::query_as("SELECT status,attempt_count FROM workflow_tasks WHERE id='kept-task'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(kept, ("leased".into(), 3));
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as("EXPLAIN QUERY PLAN SELECT id FROM workflow_tasks WHERE workflow_run_id='run' AND task_type='workflow' AND status='leased'")
            .fetch_all(&pool).await.unwrap();
        assert!(plan.iter().any(|row| row.3.contains("USING INDEX dw_workflow_tasks_run_fence (workflow_run_id=? AND task_type=? AND status=?)")), "{plan:?}");
        sqlx::query("DROP INDEX dw_workflow_tasks_run_fence").execute(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_catalog_mismatch");
    }

    #[tokio::test]
    async fn version_18_upgrade_installs_child_checkpoint_guards_without_inventing_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v18.sqlite");
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new().filename(&path).create_if_missing(true),
        )
        .await
        .unwrap();
        retained_v18_migrator().run(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO dw_query_cache VALUES ('kept','original',1)")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_upgrade_required");

        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"], 18);
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let retained: String = sqlx::query_scalar("SELECT value FROM dw_query_cache WHERE key='kept'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(retained, "original");
        let checkpoints: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_child_summary_checkpoints")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(checkpoints, 0);
        sqlx::query("DROP TRIGGER dw_child_summary_wait_delete").execute(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_catalog_mismatch");
    }

    #[tokio::test]
    async fn version_17_upgrade_preserves_existing_workflow_tasks_without_inventing_losses() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v17.sqlite");
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new().filename(&path).create_if_missing(true),
        )
        .await
        .unwrap();
        Migrator::with_migrations(vec![earlier_migration(17).unwrap().clone()])
            .run(&mut connection)
            .await
            .unwrap();
        sqlx::query("INSERT INTO workflow_tasks(id,workflow_run_id,task_type,status,attempt_count) VALUES ('legacy-task','run','workflow','leased',5)")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();

        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"], 17);
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let retained: (String, i64, i64, Option<String>) = sqlx::query_as(
            "SELECT status,attempt_count,lost_lease_count,last_lease_lost_at FROM workflow_tasks WHERE id='legacy-task'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(retained, ("leased".into(), 5, 0, None));
        pool.close().await;
    }

    #[test]
    fn maintenance_scan_predecessor_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(16).unwrap().checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/sqlite/0016_checksum.txt").trim());
        let sql: &str = migrator().iter().next().unwrap().sql.as_ref();
        for index in ["dw_workflow_runs_status_deadline", "dw_activity_executions_status", "dw_workflow_run_summaries_retention"] {
            assert_eq!(sql.matches(&format!("CREATE INDEX {index} ON ")).count(), 1);
            assert!(!earlier_migration(16).unwrap().sql.as_ref().contains(index));
        }
    }

    #[tokio::test]
    async fn version_16_upgrade_adds_maintenance_scan_indexes_and_keeps_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v16.sqlite");
        let mut connection = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path).create_if_missing(true)).await.unwrap();
        Migrator::with_migrations(vec![earlier_migration(16).unwrap().clone()]).run(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO dw_query_cache VALUES ('kept','original',1)").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_upgrade_required");
        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"], 16);
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let kept: String = sqlx::query_scalar("SELECT value FROM dw_query_cache WHERE key='kept'").fetch_one(&pool).await.unwrap();
        assert_eq!(kept, "original");
        let indexes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_schema WHERE type='index' AND name IN ('dw_workflow_runs_status_deadline','dw_activity_executions_status','dw_workflow_run_summaries_retention')")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(indexes, 3);
        sqlx::query("DROP INDEX dw_activity_executions_status").execute(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_catalog_mismatch");
    }

    #[test]
    fn supervision_predecessor_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(15).unwrap().checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/sqlite/0015_checksum.txt").trim());
        let sql: &str = migrator().iter().next().unwrap().sql.as_ref();
        assert_eq!(sql.matches("CREATE TABLE dw_child_supervisions (").count(), 1);
        assert!(!earlier_migration(15).unwrap().sql.as_ref().contains("dw_child_supervisions"));
    }

    #[tokio::test]
    async fn version_15_upgrade_adds_child_supervisions_and_keeps_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v15.sqlite");
        let mut connection = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path).create_if_missing(true)).await.unwrap();
        Migrator::with_migrations(vec![earlier_migration(15).unwrap().clone()]).run(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO dw_query_cache VALUES ('kept','original',1)").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_upgrade_required");
        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"], 15);
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let kept: String = sqlx::query_scalar("SELECT value FROM dw_query_cache WHERE key='kept'").fetch_one(&pool).await.unwrap();
        assert_eq!(kept, "original");
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_child_supervisions").fetch_one(&pool).await.unwrap();
        assert_eq!(rows, 0);
        sqlx::query("ALTER TABLE dw_child_supervisions ADD COLUMN extra TEXT").execute(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_catalog_mismatch");
    }

    #[test]
    fn storage_predecessor_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(14).unwrap().checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/sqlite/0014_checksum.txt").trim());
    }
    use super::*;
    use sqlx::{migrate::Migrate, sqlite::SqliteJournalMode};
    use std::{path::Path, process::Command, time::Duration};

    #[tokio::test]
    #[ignore = "subprocess used by interrupted_bootstrap_leaves_no_partial_schema"]
    async fn bootstrap_child() {
        let path = std::env::var("DW_SCHEMA_TEST_DATABASE").unwrap();
        let phase = std::env::var("DW_SCHEMA_TEST_PHASE").unwrap();
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .pragma("cache_size", "-64"),
        )
        .await
        .unwrap();
        let mut tx = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
        if phase == "ledger" {
            tx.ensure_migrations_table("_sqlx_migrations")
                .await
                .unwrap();
        } else {
            bootstrap(&mut tx).await.unwrap();
            let rows: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM _sqlx_migrations WHERE version=$1 AND success=1",
            )
            .bind(VERSION)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            assert_eq!(rows, 1);
            verify(&mut tx).await.unwrap();
        }
        // This receipt acknowledges an actual SQLite boundary inside the
        // still-open outer transaction. The parent sends a real SIGKILL.
        // The parent waits for the receipt to exist, so it must appear with
        // its contents: write beside it and rename into place.
        std::fs::write(format!("{path}.boundary.partial"), &phase).unwrap();
        std::fs::rename(format!("{path}.boundary.partial"), format!("{path}.boundary")).unwrap();
        loop {
            std::thread::park();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interrupted_bootstrap_leaves_no_partial_schema() {
        for phase in ["ledger", "before-commit"] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("runtime.sqlite");
            let receipt = path.with_extension("sqlite.boundary");
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runtime::schema::tests::bootstrap_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("DW_SCHEMA_TEST_DATABASE", &path)
                .env("DW_SCHEMA_TEST_PHASE", phase)
                .spawn()
                .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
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
            assert_eq!(std::fs::read_to_string(&receipt).unwrap(), phase);
            if phase == "before-commit" {
                assert!(
                    std::fs::metadata(path.with_extension("sqlite-wal"))
                        .unwrap()
                        .len()
                        > 32,
                    "dirty DDL pages must actually spill to WAL before the kill"
                );
            }
            child.kill().unwrap();
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(child.wait().unwrap().signal(), Some(9));
            let mut read_only = SqliteConnection::connect_with(
                &SqliteConnectOptions::new().filename(&path).read_only(true),
            )
            .await
            .unwrap();
            let visible: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'")
                .fetch_one(&mut read_only).await.unwrap();
            assert_eq!(visible, 0, "partial schema survived {phase}");
            read_only.close().await.unwrap();
            let runtime = super::super::Runtime::open(path.to_str().unwrap(), "test-token".into())
                .await
                .unwrap();
            let mut connection = runtime.sqlite_pool().acquire().await.unwrap();
            verify(&mut connection).await.unwrap();
            let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
                .fetch_one(&mut *connection)
                .await
                .unwrap();
            assert_eq!(integrity, "ok");
            drop(connection);
            runtime.close().await;
        }
    }

    #[tokio::test]
    async fn concurrent_fresh_nodes_share_one_complete_migration() {
        // Exercise fresh-file journal setup repeatedly; a single successful
        // group does not expose the observed startup BUSY race reliably.
        for _ in 0..16 {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("runtime.sqlite");
            let path = path.to_str().unwrap();
            let (a, b, c) = tokio::join!(
                super::super::Runtime::open(path, "test-token".into()),
                super::super::Runtime::open(path, "test-token".into()),
                super::super::Runtime::open(path, "test-token".into()),
            );
            for result in [a, b, c] {
                let runtime = result.unwrap();
                assert!(runtime.schema_ready().await);
                let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
                    .fetch_one(runtime.sqlite_pool())
                    .await
                    .unwrap();
                assert_eq!(rows, 1);
                runtime.close().await;
            }
        }
    }

    async fn assert_read_only_refusal(path: &Path) {
        let before = std::fs::read(path).unwrap();
        assert!(
            super::super::Runtime::open(path.to_str().unwrap(), "test-token".into())
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(path).unwrap(), before);
        assert!(!path.with_extension("sqlite-wal").exists());
        assert!(!path.with_extension("sqlite-shm").exists());
    }

    #[tokio::test]
    async fn user_objects_are_refused_before_journal_or_schema_mutation() {
        // LIKE's underscore wildcard must not hide names such as sqlitex_*.
        for statement in [
            "CREATE VIEW acknowledged_view AS SELECT 'preserve-this' AS value",
            "CREATE VIEW sqlitex_customer_view AS SELECT 'preserve-this' AS value",
            "CREATE TABLE sqlitex_customer_data(id TEXT); INSERT INTO sqlitex_customer_data VALUES ('preserve-this')",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("runtime.sqlite");
            let mut connection = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
            sqlx::raw_sql(statement)
                .execute(&mut connection)
                .await
                .unwrap();
            connection.close().await.unwrap();
            assert_read_only_refusal(&path).await;
        }
    }

    #[tokio::test]
    async fn old_development_schema_is_refused_without_conversion() {
        for version in [1, 2, 3] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("runtime.sqlite");
            let mut connection = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
            sqlx::raw_sql("CREATE TABLE dw_server_schema(engine TEXT,version INTEGER); CREATE TABLE acknowledged(id TEXT PRIMARY KEY); INSERT INTO acknowledged VALUES ('keep-this');")
            .execute(&mut connection).await.unwrap();
            sqlx::query("INSERT INTO dw_server_schema VALUES ('rust-development',$1)")
                .bind(version)
                .execute(&mut connection)
                .await
                .unwrap();
            connection.close().await.unwrap();
            assert_read_only_refusal(&path).await;
        }
    }

    #[tokio::test]
    async fn complete_version_three_database_and_acknowledged_queue_are_refused_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runtime.sqlite");
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        let old = Migrator::with_migrations(vec![Migration::new(
            3,
            "full frozen PHP schema and native receipts".into(),
            MigrationType::Simple,
            include_str!("../../migrations/sqlite/0003_full_schema.sql").into_sql_str(),
            false,
        )]);
        old.run(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO jobs(queue,payload,attempts,available_at,created_at) VALUES ('acknowledged','preserve original durable input',0,1,1)")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        assert_read_only_refusal(&path).await;
    }

    #[tokio::test]
    async fn php_wal_refusal_preserves_database_and_committed_frames() {
        for keep_writer in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("php.sqlite");
            let mut connection = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal),
            )
            .await
            .unwrap();
            sqlx::raw_sql("CREATE TABLE acknowledged(id TEXT PRIMARY KEY,status TEXT); INSERT INTO acknowledged VALUES ('original-id','pending');")
                .execute(&mut connection).await.unwrap();
            let mut writer = Some(connection);
            if !keep_writer {
                writer.take().unwrap().close().await.unwrap();
            }
            let database_before = std::fs::read(&path).unwrap();
            let wal_path = path.with_extension("sqlite-wal");
            let wal_before = std::fs::read(&wal_path).unwrap_or_default();
            assert_eq!(!wal_before.is_empty(), keep_writer);
            let refused =
                super::super::Runtime::open(path.to_str().unwrap(), "test-token".into()).await;
            assert!(matches!(
                refused,
                Err(super::super::RuntimeError::Refused {
                    reason: "existing_database_requires_qualified_takeover",
                    ..
                })
            ));
            assert_eq!(std::fs::read(&path).unwrap(), database_before);
            assert_eq!(
                std::fs::read(&wal_path).unwrap_or_default(),
                wal_before,
                "only an absent/zero-byte temporary WAL is equivalent"
            );
            if let Some(writer) = writer {
                writer.close().await.unwrap();
            }
            let mut ordinary =
                SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
                    .await
                    .unwrap();
            let row: (String, String) = sqlx::query_as("SELECT id,status FROM acknowledged")
                .fetch_one(&mut ordinary)
                .await
                .unwrap();
            assert_eq!(row, ("original-id".to_owned(), "pending".to_owned()));
            ordinary.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn altered_catalog_or_migration_history_cannot_enable_writes() {
        for mutation in [
            "UPDATE _sqlx_migrations SET checksum=X'00'",
            "UPDATE _sqlx_migrations SET success=0",
            "UPDATE _sqlx_migrations SET version=99",
            "DELETE FROM _sqlx_migrations",
            "DROP TABLE runtime_external_payload_backup_hold",
            "DROP INDEX workflow_runs_workflow_instance_id_run_number_unique",
            "ALTER TABLE workflow_runs ADD COLUMN unexpected TEXT",
            "UPDATE dw_server_schema SET version=99",
            "ALTER TABLE _sqlx_migrations ADD COLUMN unexpected TEXT",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("runtime.sqlite");
            let runtime = super::super::Runtime::open(path.to_str().unwrap(), "test-token".into())
                .await
                .unwrap();
            runtime.close().await;
            let mut connection = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .filename(&path)
                    .journal_mode(SqliteJournalMode::Delete),
            )
            .await
            .unwrap();
            sqlx::raw_sql(mutation)
                .execute(&mut connection)
                .await
                .unwrap();
            connection.close().await.unwrap();
            assert_read_only_refusal(&path).await;
        }
    }

    /// A database exactly as release candidates 1 and 2 bootstrapped it:
    /// schema version 7, its cumulative migration and its marker.
    async fn version_7_database(path: &Path) {
        version_7_database_in(path, SqliteJournalMode::Wal).await;
    }

    async fn version_7_database_in(path: &Path, mode: SqliteJournalMode) {
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .journal_mode(mode),
        )
        .await
        .unwrap();
        let mut tx = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
        Migrator::with_migrations(vec![earlier_migration(7).unwrap().clone()])
            .run(&mut tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO workflow_namespaces(name,description) VALUES ('kept','seeded at version 7')")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        connection.close().await.unwrap();
    }

    async fn reason<T>(result: Result<T>) -> &'static str {
        match result {
            Err(super::super::RuntimeError::Refused { reason, .. }) => reason,
            Err(error) => panic!("unexpected error {error}"),
            Ok(_) => panic!("refusal expected"),
        }
    }

    async fn raw(path: &Path, sql: &'static str) {
        let mut connection =
            SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(path))
                .await
                .unwrap();
        sqlx::raw_sql(sql).execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
    }

    #[tokio::test]
    async fn version_14_storage_upgrade_preserves_original_policy_and_object_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v14-storage.sqlite");
        let mut connection = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path).create_if_missing(true)).await.unwrap();
        Migrator::with_migrations(vec![earlier_migration(14).unwrap().clone()]).run(&mut connection).await.unwrap();
        sqlx::raw_sql("INSERT INTO workflow_namespaces(name,external_payload_storage) VALUES ('kept','{\"driver\":\"local\",\"enabled\":false,\"config\":{\"uri\":\"file:///original/root\"}}');
INSERT INTO runtime_external_payloads(id,namespace,storage_uri,storage_uri_sha256,codec,sha256,size_bytes,upload_status) VALUES ('original','kept','file:///original/root/avro/aa/object','digest','avro','original-digest',17,'ready');")
            .execute(&mut connection).await.unwrap();
        let policy: String = sqlx::query_scalar("SELECT external_payload_storage FROM workflow_namespaces WHERE name='kept'").fetch_one(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_upgrade_required");
        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"], 14);
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let namespace: (String, i64) = sqlx::query_as("SELECT external_payload_storage,external_payload_storage_generation FROM workflow_namespaces WHERE name='kept'").fetch_one(&pool).await.unwrap();
        assert_eq!(namespace, (policy, 0));
        let object: (String, String, i64, Option<String>) = sqlx::query_as("SELECT storage_uri,sha256,size_bytes,storage_binding FROM runtime_external_payloads WHERE id='original'").fetch_one(&pool).await.unwrap();
        assert_eq!(object, ("file:///original/root/avro/aa/object".into(), "original-digest".into(), 17, None));
        pool.close().await;
        assert_eq!(super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap()["status"], "current");
    }

    #[test]
    fn version_12_bootstrap_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(12).unwrap().checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/sqlite/0012_checksum.txt").trim());
    }

    #[tokio::test]
    async fn version_12_upgrade_adds_command_intents_and_keeps_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v12.sqlite");
        let mut connection = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path).create_if_missing(true)).await.unwrap();
        Migrator::with_migrations(vec![earlier_migration(12).unwrap().clone()]).run(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO dw_query_cache VALUES ('kept','original',1)").execute(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,command_type,source,status,request_id) VALUES ('legacy-signal','legacy-workflow','legacy-run','signal','control_plane','accepted','RawSignalKey'),('legacy-update','legacy-workflow','legacy-run','update','control_plane','accepted','RawUpdateKey')")
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_upgrade_required");
        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"], 12);
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let kept: String = sqlx::query_scalar("SELECT value FROM dw_query_cache WHERE key='kept'").fetch_one(&pool).await.unwrap();
        assert_eq!(kept, "original");
        let keys: Vec<(String, String, String)> = sqlx::query_as("SELECT command_type,request_id,workflow_run_id FROM workflow_commands WHERE workflow_instance_id='legacy-workflow' ORDER BY command_type")
            .fetch_all(&pool).await.unwrap();
        assert_eq!(keys, vec![("signal".into(),"RawSignalKey".into(),"legacy-run".into()),("update".into(),"RawUpdateKey".into(),"legacy-run".into())]);
        let intents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_command_intents").fetch_one(&pool).await.unwrap();
        assert_eq!(intents, 0);
        sqlx::query("ALTER TABLE dw_command_intents ADD COLUMN extra TEXT").execute(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_catalog_mismatch");
    }

    #[test]
    fn version_11_bootstrap_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(11).unwrap().checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/sqlite/0011_checksum.txt").trim());
    }

    #[tokio::test]
    async fn version_11_upgrade_adds_task_queue_pauses_and_keeps_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v11.sqlite");
        let mut connection = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path).create_if_missing(true)).await.unwrap();
        Migrator::with_migrations(vec![earlier_migration(11).unwrap().clone()]).run(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO dw_query_cache VALUES ('kept','original',1)").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_upgrade_required");
        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"], 11);
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let kept: String = sqlx::query_scalar("SELECT value FROM dw_query_cache WHERE key='kept'").fetch_one(&pool).await.unwrap();
        assert_eq!(kept, "original");
        let paused: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_task_queue_pauses").fetch_one(&pool).await.unwrap();
        assert_eq!(paused, 0);
        sqlx::query("ALTER TABLE dw_task_queue_pauses ADD COLUMN extra TEXT").execute(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_catalog_mismatch");
    }

    #[test]
    fn version_10_bootstrap_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(10).unwrap().checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/sqlite/0010_checksum.txt").trim());
    }

    #[tokio::test]
    async fn version_10_upgrade_adds_run_command_contracts_and_keeps_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v10.sqlite");
        let mut connection = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path).create_if_missing(true)).await.unwrap();
        Migrator::with_migrations(vec![earlier_migration(10).unwrap().clone()]).run(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO dw_query_cache VALUES ('kept','original',1)").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_upgrade_required");
        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"], 10);
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let kept: String = sqlx::query_scalar("SELECT value FROM dw_query_cache WHERE key='kept'").fetch_one(&pool).await.unwrap();
        assert_eq!(kept, "original");
        let bound: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dw_run_command_contracts").fetch_one(&pool).await.unwrap();
        assert_eq!(bound, 0);
        sqlx::query("DROP INDEX dw_run_command_contracts_namespace").execute(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_catalog_mismatch");
    }

    #[test]
    fn version_9_bootstrap_keeps_its_pinned_source_checksum() {
        let hex: String = earlier_migration(9).unwrap().checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/sqlite/0009_checksum.txt").trim());
    }

    #[tokio::test]
    async fn version_9_expiry_index_upgrade_preserves_rows_and_rejects_missing_indexes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v9.sqlite");
        let mut connection = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path).create_if_missing(true)).await.unwrap();
        Migrator::with_migrations(vec![earlier_migration(9).unwrap().clone()]).run(&mut connection).await.unwrap();
        sqlx::query("INSERT INTO dw_query_cache VALUES ('kept','original',1)").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"], 9);
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let kept: String = sqlx::query_scalar("SELECT value FROM dw_query_cache WHERE key='kept'").fetch_one(&pool).await.unwrap();
        assert_eq!(kept, "original");
        sqlx::query("DROP INDEX dw_poll_receipts_expiration").execute(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(reason(super::super::sqlite::open(path.to_str().unwrap()).await).await, "native_schema_catalog_mismatch");
    }

    #[test]
    fn released_version_8_bootstrap_keeps_its_checksum() {
        let hex: String = earlier_migration(8).unwrap().checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, include_str!("../../migrations/sqlite/0008_checksum.txt").trim());
    }

    #[test]
    fn released_step_files_keep_the_checksum_their_release_recorded() {
        // Release candidates 1 and 2 recorded this checksum for version 7.
        // Editing 0003-0007 would make their databases unrecognisable.
        let hex: String = earlier_migration(7)
            .unwrap()
            .checksum
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(hex, include_str!("../../migrations/sqlite/0007_checksum.txt").trim());
    }

    #[tokio::test]
    async fn version_8_upgrade_keeps_legacy_ready_origin_unknown() {
        let directory=tempfile::tempdir().unwrap();
        let path=directory.path().join("v8.sqlite");
        let mut connection=SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path).create_if_missing(true)).await.unwrap();
        Migrator::with_migrations(vec![earlier_migration(8).unwrap().clone()]).run(&mut connection).await.unwrap();
        sqlx::raw_sql("INSERT INTO workflow_instances(id,workflow_class,workflow_type,namespace) VALUES ('legacy-instance','Legacy','legacy','default');
INSERT INTO workflow_runs(id,workflow_instance_id,run_number,workflow_class,workflow_type,namespace,status) VALUES ('legacy-run','legacy-instance',1,'Legacy','legacy','default','pending');
INSERT INTO workflow_tasks(id,workflow_run_id,task_type,status,namespace,available_at,created_at) VALUES ('legacy-task','legacy-run','workflow','ready','default','2026-01-01 00:00:00','2026-01-01 00:00:00');").execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        let report=super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["from_schema_version"],8);
        let pool=super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let origin: Option<String>=sqlx::query_scalar("SELECT ready_origin_at FROM workflow_tasks WHERE id='legacy-task'").fetch_one(&pool).await.unwrap();
        assert!(origin.is_none());
        let count:i64=sqlx::query_scalar("SELECT COUNT(*) FROM workflow_tasks WHERE id='legacy-task' AND status='ready'").fetch_one(&pool).await.unwrap();
        assert_eq!(count,1);
        pool.close().await;
    }

    /// Server #1749: native 3.0.x and 3.1.x (schema 8) kept each workflow
    /// poll receipt that delivered a task for an hour under the former key
    /// prefix, and every workflow poll after `schema-upgrade` was refused with
    /// `workflow_poll_normalization_pending` until the last one expired. The
    /// upgrade retires them, keeps every other cached row, and the first poll
    /// after it claims the waiting task.
    #[tokio::test]
    async fn version_8_upgrade_retires_former_workflow_poll_receipts_so_polls_claim_at_once() {
        use crate::codec::{Value as Payload, ValueCodec};
        use serde_json::json;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v8-receipts.sqlite");
        let database = path.to_str().unwrap();
        let mut connection = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path).create_if_missing(true)).await.unwrap();
        Migrator::with_migrations(vec![earlier_migration(8).unwrap().clone()]).run(&mut connection).await.unwrap();
        let hour = chrono::Utc::now().timestamp() + 3600;
        for key in ["dw-native-workflow-poll:6f2a0c1d9e8b7a6f5e4d3c2b1a090807", "dw-native-workflow-poll:00112233445566778899aabbccddeeff",
            "dw-native-workflow-poll-v2:kept", "dw-native-query-poll:kept", "unrelated:kept"] {
            sqlx::query("INSERT INTO dw_query_cache(\"key\",value,expiration) VALUES ($1,'{\"task\":null,\"poll_status\":\"empty\"}',$2)")
                .bind(key).bind(hour).execute(&mut connection).await.unwrap();
        }
        connection.close().await.unwrap();

        let report = super::super::schema_upgrade::upgrade_sqlite(database).await.unwrap();
        assert_eq!(report["from_schema_version"], 8);
        let pool = super::super::sqlite::open(database).await.unwrap();
        let kept: Vec<String> = sqlx::query_scalar("SELECT \"key\" FROM dw_query_cache ORDER BY \"key\"").fetch_all(&pool).await.unwrap();
        assert_eq!(kept, ["dw-native-query-poll:kept", "dw-native-workflow-poll-v2:kept", "unrelated:kept"]);

        let store = super::super::store::Store::<sqlx::Sqlite>::new(pool);
        store.register(json!({"worker_id":"after-upgrade","task_queue":"upgraded","runtime":"php",
            "supported_workflow_types":["upgraded"],"supported_activity_types":["upgraded"]}), &super::super::QueryTaskConfig::default(), Some("1.20")).await.unwrap();
        let input = json!({"codec":"avro","blob":ValueCodec::new().unwrap().encode(&Payload::Array(vec![])).unwrap()});
        let started = store.start(json!({"workflow_id":"after-upgrade","workflow_type":"upgraded","task_queue":"upgraded","input":input}),
            std::collections::BTreeMap::new(), None, None).await.unwrap();
        let polled = store.poll(json!({"worker_id":"after-upgrade","task_queue":"upgraded","poll_request_id":"first-poll-after-upgrade",
            "timeout_seconds":0}), "workflow", "1.20").await.unwrap();
        assert_eq!(polled["poll_status"], "leased", "{polled}");
        assert_eq!(polled["task"]["run_id"], started["run_id"]);
        store.close().await;
    }

    #[tokio::test]
    async fn schema_upgrade_moves_version_7_to_a_fresh_current_schema() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v7.sqlite");
        version_7_database(&path).await;
        let database = path.to_str().unwrap();

        // Startup names the next step instead of opening an earlier version.
        assert_eq!(
            reason(super::super::sqlite::open(database).await).await,
            "native_schema_upgrade_required"
        );

        let report = super::super::schema_upgrade::upgrade_sqlite(database).await.unwrap();
        assert_eq!(report["from_schema_version"], 7);
        assert_eq!(report["schema_version"], VERSION);
        assert_eq!(report["status"], "upgraded");

        // The upgraded database is what a fresh bootstrap produces: verify
        // compares marker, migration ledger and catalog, and opening it runs
        // the same checks. Rows written at version 7 are kept.
        let pool = super::super::sqlite::open(database).await.unwrap();
        let fresh_path = directory.path().join("fresh.sqlite");
        let fresh = super::super::sqlite::open(fresh_path.to_str().unwrap()).await.unwrap();
        let mut upgraded = pool.acquire().await.unwrap();
        let mut reference = fresh.acquire().await.unwrap();
        assert_eq!(catalog(&mut upgraded).await.unwrap(), catalog(&mut reference).await.unwrap());
        let ledger = |connection| {
            sqlx::query_as::<_, (i64, String, bool, Vec<u8>)>(
                "SELECT version,description,success,checksum FROM _sqlx_migrations",
            )
            .fetch_all(connection)
        };
        assert_eq!(ledger(&mut *upgraded).await.unwrap(), ledger(&mut *reference).await.unwrap());
        let kept: String = sqlx::query_scalar("SELECT description FROM workflow_namespaces WHERE name='kept'")
            .fetch_one(&mut *upgraded)
            .await
            .unwrap();
        assert_eq!(kept, "seeded at version 7");
        drop((upgraded, reference));
        pool.close().await;
        fresh.close().await;

        // A rerun on the current version only verifies.
        let again = super::super::schema_upgrade::upgrade_sqlite(database).await.unwrap();
        assert_eq!(again["from_schema_version"], VERSION);
        assert_eq!(again["status"], "current");
    }

    #[tokio::test]
    async fn schema_upgrade_refuses_without_writing_what_it_cannot_recognise() {
        let directory = tempfile::tempdir().unwrap();
        for (mutation, expected) in [
            // An edited earlier catalog is not version 7 as released.
            ("ALTER TABLE workflow_namespaces ADD COLUMN unexpected TEXT", "native_schema_catalog_mismatch"),
            ("UPDATE _sqlx_migrations SET checksum=X'00'", "native_migration_history_mismatch"),
            ("UPDATE dw_server_schema SET version=99", "native_schema_newer_than_binary"),
            ("UPDATE dw_server_schema SET version=5", "unsupported_rust_schema"),
            ("UPDATE dw_server_schema SET engine='php'", "unsupported_rust_schema"),
        ] {
            let path = directory.path().join(format!("refused-{}.sqlite", ulid::Ulid::new()));
            version_7_database(&path).await;
            raw(&path, mutation).await;
            let database = path.to_str().unwrap();
            assert_eq!(
                reason(super::super::schema_upgrade::upgrade_sqlite(database).await).await,
                expected,
                "{mutation}"
            );
            // Nothing changed: still no version 8 table, ledger or marker.
            let mut connection =
                SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path).read_only(true))
                    .await
                    .unwrap();
            let added: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='dw_external_payload_deletions')",
            )
            .fetch_one(&mut connection)
            .await
            .unwrap();
            assert!(!added, "{mutation}");
            let versions: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
                .fetch_all(&mut connection)
                .await
                .unwrap();
            assert_eq!(versions, [7], "{mutation}");
            connection.close().await.unwrap();
        }
        let missing = directory.path().join("missing.sqlite");
        assert_eq!(
            reason(super::super::schema_upgrade::upgrade_sqlite(missing.to_str().unwrap()).await).await,
            "native_schema_not_initialized"
        );
        assert!(!missing.exists());
    }

    /// The journal mode and the exact bytes of a closed database file.
    async fn journal_and_bytes(path: &Path) -> (String, Vec<u8>) {
        let mut connection =
            SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(path).read_only(true))
                .await
                .unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode").fetch_one(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        (mode, std::fs::read(path).unwrap())
    }

    #[tokio::test]
    async fn schema_upgrade_leaves_a_refused_or_current_database_as_it_was() {
        let directory = tempfile::tempdir().unwrap();
        // A refused database, in rollback-journal mode, keeps its mode and bytes.
        let refused = directory.path().join("refused.sqlite");
        version_7_database_in(&refused, SqliteJournalMode::Delete).await;
        raw(&refused, "UPDATE dw_server_schema SET engine='php'").await;
        let before = journal_and_bytes(&refused).await;
        assert_eq!(before.0, "delete");
        assert_eq!(
            reason(super::super::schema_upgrade::upgrade_sqlite(refused.to_str().unwrap()).await).await,
            "unsupported_rust_schema"
        );
        assert_eq!(journal_and_bytes(&refused).await, before, "a refusal changes nothing");
        assert!(!directory.path().join("refused.sqlite-wal").exists());

        // A current database restored in rollback-journal mode is only verified.
        let current = directory.path().join("current.sqlite");
        super::super::sqlite::open(current.to_str().unwrap()).await.unwrap().close().await;
        raw(&current, "PRAGMA journal_mode=DELETE").await;
        let before = journal_and_bytes(&current).await;
        assert_eq!(before.0, "delete");
        let report = super::super::schema_upgrade::upgrade_sqlite(current.to_str().unwrap()).await.unwrap();
        assert_eq!(report["status"], "current");
        assert_eq!(journal_and_bytes(&current).await, before, "a current database is only read");

        // An upgrade keeps the file's journal mode.
        let upgraded = directory.path().join("upgraded.sqlite");
        version_7_database_in(&upgraded, SqliteJournalMode::Delete).await;
        let report = super::super::schema_upgrade::upgrade_sqlite(upgraded.to_str().unwrap()).await.unwrap();
        assert_eq!(report["status"], "upgraded");
        assert_eq!(journal_and_bytes(&upgraded).await.0, "delete");
    }
}
