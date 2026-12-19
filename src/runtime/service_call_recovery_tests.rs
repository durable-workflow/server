//! The periodic service-call recovery reads open calls, not retained ones
//! (server#1898). The pass runs every 5 s on every node, so with many
//! closed query and update calls its read must seek the open status through
//! a status-leading index, never walk the binding-kind index or the table.
use super::store::{Store, id, now};
use chrono::Duration;
use serde_json::json;
use sqlx::AssertSqlSafe;

/// The binding-kind index matches every retained query and update call.
const BINDING_KIND_INDEX: &str = "wf_service_calls_binding_kind_idx";

/// A MySQL or MariaDB JSON plan node that reads `workflow_service_calls`.
fn mysql_call_access(plan: &serde_json::Value) -> Option<&serde_json::Value> {
    if let Some(table) = plan.get("table")
        && table["table_name"].as_str() == Some("workflow_service_calls")
    {
        return Some(table);
    }
    match plan {
        serde_json::Value::Object(fields) => fields.values().find_map(mysql_call_access),
        serde_json::Value::Array(values) => values.iter().find_map(mysql_call_access),
        _ => None,
    }
}

/// Whether the plan seeks `status='accepted'` through an index, and never
/// scans the table or walks the binding-kind index.
fn seeks_open_status(backend: &str, plan: &[String]) -> bool {
    match backend {
        "SQLite" => plan.iter().any(|line| line.starts_with("SEARCH workflow_service_calls USING ") && line.contains("status=?"))
            && !plan.iter().any(|line| line.starts_with("SCAN workflow_service_calls") || line.contains(BINDING_KIND_INDEX)),
        // PostgreSQL 18 may skip-scan a (namespace, status) index for the
        // same status condition (server#1660).
        "PostgreSQL" => plan.iter().any(|line| line.contains("Index Cond: ((status)::text = 'accepted'::text)"))
            && !plan.iter().any(|line| line.contains("Seq Scan on workflow_service_calls") || line.contains(BINDING_KIND_INDEX)),
        // `possible_keys` lists the binding-kind index too; only the chosen
        // key and its access type count.
        _ => plan.iter().any(|line| {
            let plan: serde_json::Value = serde_json::from_str(line).unwrap();
            mysql_call_access(&plan).is_some_and(|table| {
                matches!(table["access_type"].as_str(), Some("ref" | "range"))
                    && table["key"].as_str() != Some(BINDING_KIND_INDEX)
                    && table["used_key_parts"].as_array().is_some_and(|parts| parts.first() == Some(&json!("status")))
            })
        }),
    }
}

store_methods! {
    /// `closed` retained query and update calls, and the open calls of one
    /// pass: two lapsed leases, one never leased past its grace, one never
    /// leased within it, one live lease, and two open workflow-run calls.
    /// Returns the ids the pass must recover.
    async fn seed_retained_service_calls(&self, closed: usize) -> Vec<String> {
        let at = now();
        let lapsed = super::timeout_cleanup::iso(at - Duration::minutes(1));
        let live = super::timeout_cleanup::iso(at + Duration::minutes(1));
        let insert = "INSERT INTO workflow_service_calls(id,namespace,endpoint_name,service_name,operation_name,status,outcome,operation_mode,resolved_binding_kind,metadata,created_at,updated_at) VALUES ($1,$2,'billing','ledger','status',$3,$4,'async',$5,$6,$7,$8)";
        let mut due = Vec::new();
        let mut tx = self.begin().await.unwrap();
        for index in 0..closed {
            let kind = if index % 2 == 0 { "workflow_query" } else { "workflow_update" };
            let status = if index % 10 == 0 { "failed" } else { "completed" };
            Self::query(insert).bind(id()).bind(self.namespace.as_ref()).bind(status).bind(status).bind(kind)
                .bind(DB::document(&json!({"caller": {"run": id()}})))
                .bind(DB::bind_time(at - Duration::days(1))).bind(DB::bind_time(at - Duration::days(1)))
                .execute(&mut *tx).await.unwrap();
        }
        let open = [
            ("workflow_query", json!({"kind": "query", "lease_expires_at": lapsed}), Duration::minutes(5), true),
            ("workflow_update", json!({"kind": "update", "lease_expires_at": lapsed}), Duration::minutes(5), true),
            ("workflow_query", json!({"kind": "query"}), Duration::minutes(5), true),
            ("workflow_update", json!({"kind": "update"}), Duration::seconds(1), false),
            ("workflow_query", json!({"kind": "query", "lease_expires_at": live}), Duration::minutes(5), false),
        ];
        for (kind, dispatch, age, recovered) in open {
            let call = id();
            Self::query(insert).bind(&call).bind(self.namespace.as_ref()).bind("accepted").bind(None::<&str>).bind(kind)
                .bind(DB::document(&json!({"service_call_dispatch": dispatch})))
                .bind(DB::bind_time(at - age)).bind(DB::bind_time(at - age))
                .execute(&mut *tx).await.unwrap();
            if recovered {
                due.push(call);
            }
        }
        for _ in 0..2 {
            Self::query(insert).bind(id()).bind(self.namespace.as_ref()).bind("accepted").bind(None::<&str>).bind("workflow_run")
                .bind(DB::document(&json!({}))).bind(DB::bind_time(at - Duration::hours(1))).bind(DB::bind_time(at - Duration::hours(1)))
                .execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
        let refresh = match DB::NAME { "MySQL" => "ANALYZE TABLE workflow_service_calls", _ => "ANALYZE workflow_service_calls" };
        sqlx::query::<DB>(AssertSqlSafe(refresh)).fetch_all(&self.pool).await.unwrap();
        due.sort();
        due
    }

    pub(super) async fn qualify_service_call_recovery_plan(&self) {
        let due = self.seed_retained_service_calls(3000).await;
        let explain = match DB::NAME { "SQLite" => "EXPLAIN QUERY PLAN ", "MySQL" => "EXPLAIN FORMAT=JSON ", _ => "EXPLAIN " };
        let explained = AssertSqlSafe(format!("{explain}{}", DB::statement(super::service_calls::handlers::RECOVERABLE_SQL)));
        let rows = sqlx::query::<DB>(explained).fetch_all(&self.pool).await.unwrap();
        let plan: Vec<String> = rows.iter().map(|row| match DB::NAME {
            "SQLite" => DB::string(row, "detail").unwrap(),
            "PostgreSQL" => DB::string(row, "QUERY PLAN").unwrap(),
            _ => DB::string(row, "EXPLAIN").unwrap(),
        }).collect();
        println!("service_call_recovery_plan backend={}: {plan:?}", DB::NAME);
        assert!(seeks_open_status(DB::NAME, &plan), "the recovery read does not seek the open status: {plan:?}");
        // The read still finds exactly the deferred calls a pass recovers.
        let open = Self::query(super::service_calls::handlers::RECOVERABLE_SQL).fetch_all(&self.pool).await.unwrap();
        assert_eq!(open.len(), 5, "only the open query and update calls");
        let mut recovered = self.recoverable_service_calls().await.unwrap();
        recovered.sort();
        assert_eq!(recovered, due);
    }
}

#[tokio::test]
async fn sqlite_service_call_recovery_seeks_open_calls_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(dir.path().join("recovery.sqlite").to_str().unwrap()).await.unwrap());
    store.qualify_service_call_recovery_plan().await;
    store.close().await;
}

#[test]
fn plans_that_walk_retained_calls_are_refused() {
    assert!(seeks_open_status("SQLite", &["SEARCH workflow_service_calls USING INDEX wf_service_calls_status_idx (status=?)".into()]));
    assert!(!seeks_open_status("SQLite", &["SEARCH workflow_service_calls USING INDEX wf_service_calls_binding_kind_idx (resolved_binding_kind=?)".into()]));
    assert!(!seeks_open_status("SQLite", &["SCAN workflow_service_calls".into()]));
    assert!(seeks_open_status("PostgreSQL", &["Index Scan using wf_service_calls_status_idx on workflow_service_calls".into(),
        "  Index Cond: ((status)::text = 'accepted'::text)".into()]));
    assert!(!seeks_open_status("PostgreSQL", &["Bitmap Heap Scan on workflow_service_calls".into(), "  Filter: ((status)::text = 'accepted'::text)".into(),
        "  ->  Bitmap Index Scan on wf_service_calls_binding_kind_idx".into()]));
    let mysql = |key: &str, access: &str, part: &str| json!({"query_block": {"table": {"table_name": "workflow_service_calls",
        "access_type": access, "possible_keys": ["wf_service_calls_status_idx", BINDING_KIND_INDEX], "key": key,
        "used_key_parts": [part]}}}).to_string();
    assert!(seeks_open_status("MySQL", &[mysql("wf_service_calls_status_idx", "ref", "status")]));
    assert!(!seeks_open_status("MySQL", &[mysql("wf_service_calls_status_idx", "index_merge", "status")]));
    assert!(!seeks_open_status("MySQL", &[mysql("wf_service_calls_binding_kind_idx", "range", "resolved_binding_kind")]));
    assert!(!seeks_open_status("MySQL", &[json!({"query_block": {"table": {"table_name": "workflow_service_calls", "access_type": "ALL"}}}).to_string()]));
}
