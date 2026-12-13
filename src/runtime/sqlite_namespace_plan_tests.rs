//! SQLite keeps no table statistics, so it can pick `workflow_tasks`'
//! namespace index for a predicate that also names a far more selective
//! index. With one namespace that index matches every retained task, and the
//! statements below slowed as completed work accumulated: Native SQLite
//! five-step races slowed 2.4-2.6x over seven reps on a 2-vCPU VPS (Server
//! #1671). Each SQLite statement must read `workflow_tasks` through the
//! intended index on the real bootstrapped schema.
use super::store::Store;
use sqlx::AssertSqlSafe;

async fn plan(pool: &sqlx::SqlitePool, sql: &'static str, binds: usize) -> Vec<String> {
    let mut query = sqlx::query::<sqlx::Sqlite>(AssertSqlSafe(format!("EXPLAIN QUERY PLAN {}", <sqlx::Sqlite as super::backend::Backend>::statement(sql))));
    for _ in 0..binds {
        query = query.bind("plan");
    }
    let rows = query.fetch_all(pool).await.unwrap();
    rows.iter().map(|row| sqlx::Row::get::<String, _>(row, "detail")).collect()
}

#[tokio::test]
async fn sqlite_worker_slot_and_registration_reads_avoid_the_namespace_index() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(dir.path().join("plans.sqlite").to_str().unwrap()).await.unwrap());
    for (name, sql, binds, index) in [
        ("workflow slot", super::carried_polls::occupied_workflow_slots_sql("sqlite"), 6, "workflow_tasks_status_available_at_index (status=?)"),
        ("activity slot", super::carried_polls::occupied_activity_slots_sql("sqlite"), 3, "workflow_tasks_status_available_at_index (status=?)"),
        ("registration page", super::task_queues::SQLITE_PAGE_WORKERS, 4, "dw_workflow_tasks_run_fence (workflow_run_id=?"),
        // Server #1683: the list's ready types and lease losses in one statement.
        ("page task decorations", super::task_queues::SQLITE_PAGE_TASK_DECORATIONS, 6, "dw_workflow_tasks_run_fence (workflow_run_id=?"),
    ] {
        let lines = plan(&store.pool, sql, binds).await;
        assert!(lines.iter().all(|line| !line.contains("workflow_tasks_namespace_index")), "{name}: {lines:?}");
        assert!(lines.iter().any(|line| line.contains(index)), "{name}: {lines:?}");
    }
    // The legacy workflow-poll probe seeks its key range, not every
    // unexpired cache entry.
    let lines = plan(&store.pool, <sqlx::Sqlite as super::backend::Backend>::WORKFLOW_POLL_LEGACY_ACTIVE, 1).await;
    assert!(lines.iter().any(|line| line.contains("sqlite_autoindex_dw_query_cache_1 (key>? AND key<?)")), "{lines:?}");
    // The shared statements MySQL and PostgreSQL run keep the plain predicate.
    assert!(!super::carried_polls::occupied_workflow_slots_sql("mysql").contains('+'));
    assert!(!super::carried_polls::occupied_activity_slots_sql("pgsql").contains('+'));
    store.close().await;
}
