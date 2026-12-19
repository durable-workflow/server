//! Real SQL and transition controls shared by all supported storage suites.
use super::{backend::Backend, store::{Store, id, now}, poll_sweeps::{Config, Sweeps}};
use serde_json::json;
use sqlx::AssertSqlSafe;
use std::{collections::BTreeMap, sync::Arc, time::{Duration, Instant}};

fn status_index(line: &str) -> bool {
    ["dw_workflow_tasks_poll", "workflow_tasks_namespace_queue_status_idx",
        "workflow_tasks_fairness_class_index", "workflow_tasks_dispatch_order_index",
        "workflow_tasks_status_available_at_index", "dw_workflow_tasks_scoped_dispatch"].iter().any(|name| line.contains(name))
}

/// The same-run fence probe (Server #1282) on its own index (Server #1327).
const FENCE_INDEX: &str = "dw_workflow_tasks_run_fence";

fn postgres_live_status_seek(plan: &[String]) -> bool {
    let mut found = false;
    for (index, line) in plan.iter().enumerate() {
        // The fence probe reads one run's tasks, not a status range.
        if line.contains(FENCE_INDEX) || line.contains(" on workflow_tasks o ") || line.contains(" on workflow_tasks o_") {
            continue;
        }
        if line.contains("Index Scan") && (line.contains("workflow_tasks_") || line.contains("dw_workflow_tasks_")) {
            if !status_index(line) || !plan.get(index + 1).is_some_and(|next| next.contains("Index Cond:") && next.contains("status")) {
                return false;
            }
            found = true;
        }
    }
    found && !plan.iter().any(|line| line.contains("Seq Scan on workflow_tasks") || line.contains("Index Only Scan using workflow_tasks_workflow_run_id_index"))
}

fn mysql_live_status_seek(plan: &serde_json::Value) -> bool {
    if let Some(table) = plan.get("table") {
        let key = table["key"].as_str();
        let parts = table["used_key_parts"].as_array();
        if matches!(table["table_name"].as_str(), Some("t" | "workflow_tasks"))
            && key.is_some_and(status_index)
            && parts.is_some_and(|parts| parts.iter().any(|value| value.as_str() == Some("status")))
        { return true; }
    }
    match plan {
        serde_json::Value::Object(fields) => fields.values().any(mysql_live_status_seek),
        serde_json::Value::Array(values) => values.iter().any(mysql_live_status_seek),
        _ => false,
    }
}

/// The index each MySQL fence probe (`o`) reads.
fn mysql_fence_keys(plan: &serde_json::Value, keys: &mut Vec<String>) {
    match plan {
        serde_json::Value::Object(fields) => {
            if fields.get("table_name").and_then(serde_json::Value::as_str) == Some("o") {
                keys.push(fields.get("key").and_then(serde_json::Value::as_str).unwrap_or_default().to_owned());
            }
            for child in fields.values() { mysql_fence_keys(child, keys); }
        }
        serde_json::Value::Array(values) => for value in values { mysql_fence_keys(value, keys); },
        _ => {}
    }
}

store_methods! {
    async fn poll_work_count(&self, table: &'static str) -> i64 {
        Self::scalar(table).fetch_one(&self.pool).await.unwrap()
    }

    async fn poll_work_family_count(&self, workflow: bool) -> usize {
        let prefix = if workflow { "dw-native-workflow-poll:" } else { "dw-native-query-poll:" };
        let rows = Self::query(DB::QUERY_CACHE_PAGE).bind("").fetch_all(&self.pool).await.unwrap();
        rows.iter().filter(|row| DB::string(row, "key").unwrap().starts_with(prefix)).count()
    }

    async fn poll_work_seed(&self) -> String {
        let run = self.start(json!({"workflow_id":format!("poll-work-{}",id()), "workflow_type":"bounds",
            "task_queue":"bounds", "input":{"codec":"avro","blob":"AA=="}}), BTreeMap::new(), None, None).await.unwrap();
        let task = Self::query("SELECT id FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow'")
            .bind(run["run_id"].as_str().unwrap()).fetch_one(&self.pool).await.unwrap();
        DB::string(&task, "id").unwrap()
    }

    async fn poll_work_receipt(&self, task: &str, request: &str, seconds: i64) {
        Self::query("INSERT INTO dw_poll_receipts(namespace,worker_id,kind,request_id,task_id,attempt,response,expires_at) VALUES ($1,'bounds-worker','activity',$2,$3,1,$4,$5)")
            .bind(self.namespace.as_ref()).bind(request).bind(task).bind(DB::document(&json!({"original":"receipt"})))
            .bind(DB::bind_time(now() + chrono::TimeDelta::seconds(seconds))).execute(&self.pool).await.unwrap();
    }

    pub(super) async fn qualify_poll_sweeps(&mut self) {
        self.poll_sweep_config = Config { interval: Duration::from_secs(3600), batch: 7 };
        self.poll_sweeps = Arc::new(Sweeps::default());
        let task = self.poll_work_seed().await;
        Self::query("UPDATE workflow_tasks SET status='completed' WHERE id=$1").bind(&task).execute(&self.pool).await.unwrap();
        for index in 0..20 {
            for prefix in ["dw-native-workflow-poll:", "dw-native-query-poll:"] {
                Self::query(DB::QUERY_CACHE_INSERT).bind(format!("{prefix}{index:03}"))
                    .bind("{\"expired\":true}").bind(1_i64).execute(&self.pool).await.unwrap();
            }
            self.poll_work_receipt(&task, &format!("receipt-{index:03}"), index - 100).await;
        }
        // A sweep removes at most one configured batch, and namespaces share
        // that interval. Other families have independent throttle slots.
        let mut tx = self.begin().await.unwrap();
        self.sweep_workflow_poll_rows(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(self.poll_work_family_count(true).await, 13);
        let other = self.in_namespace("other");
        let mut tx = other.begin().await.unwrap();
        other.sweep_workflow_poll_rows(&mut tx).await.unwrap();
        self.sweep_poll_rows(&mut tx).await.unwrap();
        self.sweep_poll_receipts(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(self.poll_work_family_count(true).await, 13);
        assert_eq!(self.poll_work_family_count(false).await, 13);
        assert_eq!(self.poll_work_count("SELECT COUNT(*) FROM dw_poll_receipts").await, 13);
        let mut tx = self.begin().await.unwrap();
        self.sweep_poll_rows(&mut tx).await.unwrap();
        self.sweep_poll_receipts(&mut tx).await.unwrap();
        // Expired point reads remain absent while the sweep is throttled.
        assert!(Self::workflow_poll_row(&mut tx, "dw-native-workflow-poll:019").await.unwrap().is_none());
        assert!(Self::poll_row(&mut tx, "dw-native-query-poll:019").await.unwrap().is_none());
        tx.commit().await.unwrap();
        assert_eq!(self.poll_work_family_count(true).await, 12);
        assert_eq!(self.poll_work_count("SELECT COUNT(*) FROM dw_poll_receipts").await, 13);
        self.register(json!({"worker_id":"bounds-worker","task_queue":"bounds","runtime":"php",
            "supported_workflow_types":["bounds"],"supported_activity_types":["bounds"]}), &super::QueryTaskConfig::default(), None).await.unwrap();
        let body = json!({"worker_id":"bounds-worker","task_queue":"bounds","poll_request_id":"receipt-019","timeout_seconds":0});
        let mut tx = self.begin().await.unwrap();
        assert!(self.claim_in(&mut tx, &body, "activity", "1.20", None, None).await.unwrap().is_none());
        tx.commit().await.unwrap();
        assert_eq!(self.poll_work_count("SELECT COUNT(*) FROM dw_poll_receipts").await, 12);
        // Unexpired receipts and expired receipts whose task is still leased
        // retain the original fence. Cleanup must not loosen either one.
        self.poll_work_receipt(&task, "future", 60).await;
        let mut tx = self.begin().await.unwrap();
        let mut future = body.clone();
        future["poll_request_id"] = json!("future");
        let error = self.claim_in(&mut tx, &future, "activity", "1.20", None, None).await.unwrap_err();
        assert!(format!("{error:?}").contains("poll_cached_task_expired"));
        tx.rollback().await.unwrap();
        Self::query("UPDATE workflow_tasks SET status='leased',lease_owner='bounds-worker',attempt_count=1,lease_expires_at=$1 WHERE id=$2")
            .bind(DB::bind_time(now() + chrono::TimeDelta::seconds(60))).bind(&task).execute(&self.pool).await.unwrap();
        let mut tx = self.begin().await.unwrap();
        let mut old = body.clone();
        old["poll_request_id"] = json!("receipt-018");
        assert_eq!(self.claim_in(&mut tx, &old, "activity", "1.20", None, None).await.unwrap(), Some(json!({"original":"receipt"})));
        tx.commit().await.unwrap();
        // An expired receipt with an unverifiable/null lease deadline is also
        // protected, exactly as the old SQL's three-valued predicate was.
        Self::query("UPDATE workflow_tasks SET lease_expires_at=NULL WHERE id=$1").bind(&task).execute(&self.pool).await.unwrap();
        self.poll_sweeps = Arc::new(Sweeps::default());
        let mut tx = self.begin().await.unwrap();
        self.sweep_poll_receipts(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(self.poll_work_count("SELECT COUNT(*) FROM dw_poll_receipts").await, 13);
        // Rollback publishes no deletion, but still consumes this server's
        // physical sweep interval. Logical point expiry remains independent.
        Self::query("UPDATE workflow_tasks SET status='completed' WHERE id=$1").bind(&task).execute(&self.pool).await.unwrap();
        self.poll_sweeps = Arc::new(Sweeps::default());
        let mut tx = self.begin().await.unwrap();
        self.sweep_poll_receipts(&mut tx).await.unwrap();
        tx.rollback().await.unwrap();
        let mut tx = self.begin().await.unwrap();
        self.sweep_poll_receipts(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(self.poll_work_count("SELECT COUNT(*) FROM dw_poll_receipts").await, 13);

        // Even without its own receipt or ready activity, this poll must
        // take a writer turn to run the due physical sweep.
        self.poll_sweeps = Arc::new(Sweeps::default());
        let empty = self.poll(json!({"worker_id":"bounds-worker","task_queue":"bounds",
            "poll_request_id":id(),"timeout_seconds":0}), "activity", "1.20").await.unwrap();
        assert_eq!(empty["poll_status"], "empty");
        assert_eq!(self.poll_work_count("SELECT COUNT(*) FROM dw_poll_receipts").await, 6);
        #[cfg(debug_assertions)]
        self.qualify_empty_activity_first_probe().await;
    }

    #[cfg(debug_assertions)]
    async fn qualify_empty_activity_first_probe(&self) {
        use super::poll_pauses::{PollPoint, pause_workflow_poll};
        use std::sync::atomic::Ordering::Relaxed;

        // Hold the workflow lease before admitting the poll, so there is
        // neither an activity candidate nor a new cross-kind wake.
        self.poll_work_seed().await;
        let task = self.poll(json!({"worker_id":"bounds-worker","task_queue":"bounds","timeout_seconds":0}),
            "workflow", "1.20").await.unwrap()["task"].clone();
        let request = id();
        let pause = pause_workflow_poll(&request, PollPoint::Waiting);
        let before = self.test_transitions.load(Relaxed);
        let same_namespace = self.in_namespace(self.namespace.as_ref());
        let body = json!({"worker_id":"bounds-worker","task_queue":"bounds",
            "poll_request_id":request,"timeout_seconds":20});
        let mut immediate = body.clone();
        immediate["timeout_seconds"] = json!(0);
        let empty = self.poll(immediate, "activity", "1.20").await.unwrap();
        assert_eq!(empty["poll_status"], "empty");
        assert_eq!(self.test_transitions.load(Relaxed), before, "empty immediate probe holds no transition");

        let held_body = body.clone();
        let waiting = tokio::spawn(async move { same_namespace.poll(held_body, "activity", "1.20").await });
        tokio::time::timeout(Duration::from_secs(5), pause.reached).await.unwrap().unwrap();
        assert_eq!(self.test_transitions.load(Relaxed), before, "empty first probe holds no transition");

        let completion = self.complete_or_checkpoint(task["task_id"].as_str().unwrap(), json!({
            "lease_owner":"bounds-worker", "workflow_task_attempt":task["workflow_task_attempt"],
            "commands":[{"type":"schedule_activity","activity_type":"bounds",
                "arguments":{"codec":"avro","blob":"AA=="},
                "retry_policy":{"max_attempts":2,"backoff_seconds":[]},
                "start_to_close_timeout":120,"schedule_to_close_timeout":600}]
        }), Arc::new(tokio::sync::Semaphore::new(1)), Default::default(), None,
            super::carried_polls::Config{protocol:Some("1.20"),pages:Default::default(),default_wait:30},
            Default::default(), None, None).await.unwrap();

        // The immediate poll has read the absent receipt, but not the live
        // task. Let the held poll win the same request and commit its lease
        // before the immediate poll reads task readiness.
        let between_reads = pause_workflow_poll(&request, PollPoint::ActivityReceiptRead);
        let mut same_namespace = self.in_namespace(self.namespace.as_ref());
        // The two probes model different nodes, so the paused reader must
        // not consume the only read permit of the poll committing the lease.
        same_namespace.probe_slots = super::probe_connections::slots(self.pool.options().get_max_connections());
        let mut immediate = body.clone();
        immediate["timeout_seconds"] = json!(0);
        let duplicate = tokio::spawn(async move { same_namespace.poll(immediate, "activity", "1.20").await });
        tokio::time::timeout(Duration::from_secs(5), between_reads.reached).await.unwrap().unwrap();
        pause.release.send(()).unwrap();
        let leased = tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap().unwrap();
        assert_eq!(leased["poll_status"], "leased");
        assert!(completion["created_task_ids"].as_array().unwrap().contains(&leased["task"]["task_id"]));
        between_reads.release.send(()).unwrap();
        let duplicate = tokio::time::timeout(Duration::from_secs(5), duplicate).await.unwrap().unwrap().unwrap();
        assert_eq!(duplicate["task"], leased["task"]);
        let replay = self.poll(body, "activity", "1.20").await.unwrap();
        assert_eq!(replay["task"], leased["task"]);
    }

    async fn poll_work_candidates(&self, sql: &str, wake: bool) -> Vec<String> {
        let at = now();
        let sets = if !wake && sql == DB::statement(DB::TASK_CANDIDATES_SQL).as_ref() { DB::TASK_CANDIDATE_BIND_SETS } else { 1 };
        let mut query = sqlx::query::<DB>(AssertSqlSafe(sql));
        for _ in 0..sets {
            query = query.bind(self.namespace.as_ref()).bind("bounds").bind(if wake {"activity"} else {"workflow"})
                .bind(DB::bind_time(at)).bind(DB::bind_time(at));
            if !wake { query = query.bind(None::<&str>).bind(DB::bind_time(at)); }
        }
        let rows = query.fetch_all(&self.pool).await.unwrap();
        rows.iter().map(|row| DB::string(row, "id").unwrap()).collect()
    }

    async fn poll_work_plan(&self, sql: &'static str, wake: bool) -> Vec<String> {
        let explain = match DB::NAME {
            "SQLite" => "EXPLAIN QUERY PLAN ",
            "MySQL" => "EXPLAIN FORMAT=JSON ",
            _ => "EXPLAIN ",
        };
        let mut query = sqlx::query::<DB>(AssertSqlSafe(format!("{explain}{}", DB::statement(sql))));
        let lease_at = now();
        let ready_at = now();
        let sets = if wake { 1 } else { DB::TASK_CANDIDATE_BIND_SETS };
        for _ in 0..sets {
            query = query.bind(self.namespace.as_ref()).bind("bounds").bind(if wake {"activity"} else {"workflow"})
                .bind(DB::bind_time(lease_at)).bind(DB::bind_time(ready_at));
            if !wake { query = query.bind(None::<&str>).bind(DB::bind_time(lease_at)); }
        }
        let rows = query.fetch_all(&self.pool).await.unwrap();
        let mut plan = Vec::new();
        for row in rows {
            let line = match DB::NAME {
                "SQLite" => DB::string(&row, "detail").unwrap(),
                "PostgreSQL" => DB::string(&row, "QUERY PLAN").unwrap(),
                "MySQL" => DB::string(&row, "EXPLAIN").unwrap(),
                _ => unreachable!(),
            };
            plan.push(line);
        }
        plan
    }

    pub(super) async fn qualify_poll_query_plans(&self) {
        let task = self.poll_work_seed().await;
        for size in [1, 7200] {
            if size > 1 {
                let mut tx = self.begin().await.unwrap();
                for index in 1..size {
                    Self::query("INSERT INTO workflow_tasks(id,workflow_run_id,namespace,queue,task_type,status,priority,available_at) SELECT $1,workflow_run_id,namespace,$2,$3,$4,priority,available_at FROM workflow_tasks WHERE id=$5")
                        .bind(id()).bind(if (100..350).contains(&index) {"other"} else {"bounds"})
                        .bind(if (350..600).contains(&index) {"activity"} else {"workflow"})
                        .bind(if index < 600 {"ready"} else {"completed"}).bind(&task).execute(&mut *tx).await.unwrap();
                }
                tx.commit().await.unwrap();
            }
            for (sql, wake) in [(DB::TASK_CANDIDATES_SQL, false),(DB::POLL_WAKE_TASKS_SQL,true)] {
                let compiled = DB::statement(sql);
                let predecessor = if matches!(DB::NAME, "MySQL" | "PostgreSQL") && !wake {
                    DB::statement(super::store::TASK_CANDIDATES_SQL)
                } else { compiled.clone() };
                let predecessor = predecessor.replace(" AND t.status IN ('ready','leased')", "")
                    .replace(" FORCE INDEX (dw_workflow_tasks_poll) STRAIGHT_JOIN ", " JOIN ");
                // The shared template reads JSON with PostgreSQL's operator.
                let predecessor = if DB::NAME == "MySQL" {
                    predecessor.replace("t.payload->>'resume_source_kind'", "JSON_UNQUOTE(JSON_EXTRACT(t.payload,'$.resume_source_kind'))")
                        .replace("o.payload->>'resume_source_kind'", "JSON_UNQUOTE(JSON_EXTRACT(o.payload,'$.resume_source_kind'))")
                } else { predecessor };
                let expected = self.poll_work_candidates(&predecessor, wake).await;
                let actual = self.poll_work_candidates(&compiled, wake).await;
                assert_eq!(actual, expected, "{size} tasks / wake={wake}");
                assert_eq!(actual.len(), if size == 1 {1} else {100});
                let mut samples = Vec::new();
                for _ in 0..5 {
                    let start = Instant::now();
                    self.poll_work_candidates(&predecessor, wake).await;
                    let old = start.elapsed().as_nanos();
                    let start = Instant::now();
                    self.poll_work_candidates(&compiled, wake).await;
                    samples.push((old, start.elapsed().as_nanos()));
                }
                println!("poll_sql_source_samples backend={} tasks={size} wake={wake} old_new_ns={samples:?}", DB::NAME);
                if size == 1 { continue; }
                let raw = self.poll_work_plan(sql, wake).await;
                println!("poll_query_plan backend={} wake={wake} statistics=before_explicit_refresh: {raw:?}", DB::NAME);
                // The disposable fixture was bulk-loaded in one transaction.
                // Refresh its statistics, never production planner settings.
                Self::query(if DB::NAME == "MySQL" { "ANALYZE TABLE workflow_tasks" } else { "ANALYZE workflow_tasks" })
                    .execute(&self.pool).await.unwrap();
                let plan = self.poll_work_plan(sql, wake).await;
                println!("poll_query_plan backend={} wake={wake} statistics=after_explicit_refresh: {plan:?}", DB::NAME);
                // Inspect actual status key use. Bitmap alternatives may be
                // cheaper than the widest poll index; scope/run-only walks
                // still fail this control.
                match DB::NAME {
                    "SQLite" => assert!(plan.iter().any(|line| status_index(line) && line.contains("status=?")), "{plan:?}"),
                    "PostgreSQL" => assert!(postgres_live_status_seek(&plan), "{plan:?}"),
                    "MySQL" => assert!(plan.iter().any(|line| mysql_live_status_seek(&serde_json::from_str(line).unwrap())), "{plan:?}"),
                    _ => unreachable!(),
                }
                assert!(!plan.iter().any(|line| line.contains("Seq Scan on workflow_tasks") || line == "SCAN t"), "{plan:?}");
                if !wake {
                    // The fence probe never walks every task of the run.
                    match DB::NAME {
                        "SQLite" => {
                            let probe = format!("INDEX {FENCE_INDEX} (workflow_run_id=? AND task_type=? AND status=?)");
                            assert!(plan.iter().any(|line| line.starts_with("SEARCH o USING ") && line.ends_with(&probe)), "{plan:?}");
                            assert!(!plan.iter().any(|line| line.contains("workflow_tasks_workflow_run_id_index") || line == "SCAN o"), "{plan:?}");
                        }
                        "PostgreSQL" => assert!(!plan.iter().any(|line| line.contains("workflow_tasks_workflow_run_id_index")), "{plan:?}"),
                        _ => {
                            let mut keys = Vec::new();
                            for line in &plan { mysql_fence_keys(&serde_json::from_str(line).unwrap(), &mut keys); }
                            assert!(!keys.is_empty() && keys.iter().all(|key| key == FENCE_INDEX), "{plan:?}");
                        }
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn sqlite_sweeps_and_poll_query_plans_are_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::<sqlx::Sqlite>::new(super::sqlite::open(dir.path().join("sweeps.sqlite").to_str().unwrap()).await.unwrap());
    store.qualify_poll_sweeps().await;
    let plan: Vec<(i64,i64,i64,String)> = sqlx::query_as(AssertSqlSafe(format!("EXPLAIN QUERY PLAN {}", sqlx::Sqlite::POLL_RECEIPT_CLEANUP_SQL)))
        .bind(sqlx::Sqlite::bind_time(now())).bind(sqlx::Sqlite::bind_time(now())).bind(7_i64).fetch_all(&store.pool).await.unwrap();
    assert!(plan.iter().any(|row| row.3.contains("SEARCH p USING INDEX dw_poll_receipts_expiration")), "{plan:?}");
    store.close().await;
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(dir.path().join("plans.sqlite").to_str().unwrap()).await.unwrap());
    store.qualify_poll_query_plans().await;
    store.close().await;
}

#[tokio::test]
async fn a_due_sweep_waits_for_the_database_transition_lock() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(dir.path().join("locked.sqlite").to_str().unwrap()).await.unwrap());
    Store::<sqlx::Sqlite>::query(sqlx::Sqlite::QUERY_CACHE_INSERT).bind("dw-native-query-poll:locked").bind("{}").bind(1_i64).execute(&store.pool).await.unwrap();
    let held = store.begin().await.unwrap();
    let other = store.in_namespace("other");
    let (sent, started) = tokio::sync::oneshot::channel();
    let pending = tokio::spawn(async move {
        sent.send(()).unwrap();
        let mut tx = other.begin().await.unwrap();
        other.sweep_poll_rows(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
    });
    started.await.unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(!pending.is_finished());
    assert_eq!(store.poll_work_count("SELECT COUNT(*) FROM dw_query_cache").await, 1);
    held.rollback().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), pending).await.unwrap().unwrap();
    assert_eq!(store.poll_work_count("SELECT COUNT(*) FROM dw_query_cache").await, 0);
    store.close().await;
}
