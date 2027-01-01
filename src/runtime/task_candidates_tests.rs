//! What a poll reads, compared with a query that asks for the same in the
//! plainest way, and how the databases read it.
use super::{QueryTaskConfig, backend::Backend, priority_fairness::FAIRNESS_BATCH, sql_text::Sql, store::{Store, id, now}, task_candidates::{Lanes, PAGE, Wanted}};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// An open run of the previous schema with a workflow task, and two activity
/// tasks whose activity nobody knows any more.
pub(super) const LOST_ACTIVITIES: &str = "INSERT INTO workflow_instances(id,namespace,workflow_class,workflow_type) VALUES ('kept','default','kept','kept');
INSERT INTO workflow_runs(id,workflow_instance_id,run_number,namespace,workflow_class,workflow_type,status,compatibility) VALUES ('kept','kept',1,'default','kept','kept','waiting','build');
INSERT INTO workflow_tasks(id,workflow_run_id,namespace,queue,task_type,status,payload,created_at) VALUES ('workflow','kept','default','q','workflow','ready','{}','2026-12-01 00:00:00'),
('gone','kept','default','q','activity','ready','{\"activity_execution_id\":\"gone\"}','2026-12-01 00:00:00'),('unknown','kept','default','q','activity','ready',NULL,'2026-12-01 00:00:00');";

/// The tasks after the upgrade. The list of runs shows the ones with an error as needing attention.
pub(super) const TASKS_AFTER: &str = "SELECT CONCAT(t.id,':',t.type,':',t.compatibility,':',CASE WHEN t.last_claim_failed_at IS NOT NULL AND t.last_claim_error LIKE '%no worker gets it%' THEN 'shown' ELSE 'fine' END) FROM workflow_tasks t ORDER BY t.id";
pub(super) const TASKS_EXPECTED: [&str; 3] = ["gone::build:shown", "unknown::build:shown", "workflow:kept:build:fine"];

/// Each part of the statement: by how many columns it seeks in the index, and
/// whether it sorts.
fn mysql_parts(plan: &Value, parts: &mut Vec<(usize, bool)>) {
    fn read(value: &Value, seeks: &mut usize, sorts: &mut bool) {
        match value {
            Value::Object(fields) => {
                let keys = fields.get("used_key_parts").and_then(Value::as_array).map_or(0, Vec::len);
                if fields.get("table_name") == Some(&json!("t")) && fields.get("key") == Some(&json!("dw_workflow_tasks_type")) {
                    *seeks = keys;
                }
                *sorts |= fields.contains_key("filesort") || fields.get("using_filesort") == Some(&json!(true));
                fields.values().for_each(|child| read(child, seeks, sorts));
            }
            Value::Array(items) => items.iter().for_each(|item| read(item, seeks, sorts)),
            _ => {}
        }
    }
    match plan {
        Value::Object(fields) => for (key, child) in fields {
            match child.as_array() {
                Some(specifications) if key == "query_specifications" => parts.extend(specifications.iter().map(|part| {
                    let (mut seeks, mut sorts) = (0, false);
                    read(part, &mut seeks, &mut sorts);
                    (seeks, sorts)
                })),
                _ => mysql_parts(child, parts),
            }
        },
        Value::Array(items) => items.iter().for_each(|item| mysql_parts(item, parts)),
        _ => {}
    }
}

store_methods! {
    /// Waiting tasks of four types, in every state that decides whether a poll
    /// gets one.
    async fn candidate_tasks(&self, queue: &str) {
        self.register(json!({"worker_id":format!("{queue}-worker"),"task_queue":queue,"runtime":"php",
            "supported_workflow_types":["one"],"supported_activity_types":[]}), &QueryTaskConfig::default()).await.unwrap();
        let at = now();
        let mut runs = Vec::new();
        for (index, (name, status, build)) in [("one","pending",None),("one","waiting",Some("build")),("two","running",None),("two","completed",None),
            ("other","pending",None),("One","pending",None),("one","cancelled",None),("two","pending",None)].into_iter().enumerate()
        {
            let started = self.start(json!({"workflow_id":format!("{queue}-{index}"),"workflow_type":name,"task_queue":"elsewhere",
                "input":{"codec":"avro","blob":"AA=="}}), BTreeMap::new(), None, None).await.unwrap();
            let run = started["run_id"].as_str().unwrap().to_owned();
            Self::query("UPDATE workflow_runs SET status=$1,compatibility=$2 WHERE id=$3").bind(status).bind(build).bind(&run)
                .execute(&self.pool).await.unwrap();
            runs.push((run, name, build));
        }
        let mut tx = self.begin().await.unwrap();
        for index in 0..900_usize {
            let (run, name, build) = &runs[index % runs.len()];
            // Live leases keep a run's other workflow tasks back. Only the last run has some.
            let leased = index % 9 == 0;
            let live = leased && index % runs.len() == runs.len() - 1;
            let moment = |seconds: i64| DB::optional_time(Some(at + chrono::TimeDelta::seconds(seconds)));
            Self::query("INSERT INTO workflow_tasks(id,workflow_run_id,namespace,queue,task_type,status,priority,available_at,lease_expires_at,compatibility,type) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)")
                .bind(id()).bind(run).bind(if index % 31 == 0 { "foreign" } else { self.namespace.as_ref() })
                .bind(if index % 29 == 0 { "elsewhere" } else { queue }).bind(if index % 3 == 0 { "activity" } else { "workflow" })
                .bind(if leased { "leased" } else { "ready" }).bind(4 + (index % 4) as i64)
                .bind(moment(if index % 13 == 0 { 600 } else { -600 + (index * 37 % 500) as i64 }))
                .bind(if leased { moment(if live { 600 } else { -5 }) } else { DB::optional_time(None) })
                .bind(match index % 7 { 0 => Some("other"), 1 => Some("build"), _ => *build }).bind(*name)
                .execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
    }

    async fn plainly_wanted(&self, wanted: &Wanted<'_>) -> Vec<String> {
        let types: Vec<&str> = wanted.types.iter().copied().collect();
        let mut sql = Sql::new("SELECT t.id,t.type FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id WHERE t.namespace=", DB::NAME == "MySQL");
        sql.text(wanted.namespace).push(" AND t.queue=").text(wanted.queue).push(" AND t.task_type=").text(wanted.kind).push(" AND t.available_at<=").time(wanted.at);
        sql.push(" AND (r.status IN ('pending','running','waiting') OR r.status='cancelled' AND t.task_type='activity')");
        sql.push(" AND (t.status='ready' OR t.status='leased' AND t.task_type='workflow' AND t.lease_expires_at<=").time(wanted.at);
        sql.push(") AND COALESCE(t.compatibility,").text(wanted.build.unwrap_or("none")).push(")=").text(wanted.build.unwrap_or("none"));
        sql.push(" AND (t.task_type='activity' OR t.workflow_run_id NOT IN (SELECT o.workflow_run_id FROM workflow_tasks o WHERE o.task_type='workflow' AND o.status='leased' AND o.lease_expires_at>").time(wanted.at);
        sql.push(")) ORDER BY t.priority,t.available_at,t.id");
        sql.query::<DB>().fetch_all(&self.pool).await.unwrap().iter()
            .filter(|row| types.contains(&DB::string(row, "type").unwrap().as_str()))
            .map(|row| DB::string(row, "id").unwrap()).collect()
    }

    /// Reads everything page by page, as claims do that can take none of it.
    async fn read_pages(&self, wanted: &Wanted<'_>) -> Vec<String> {
        let mut connection = self.pool.acquire().await.unwrap();
        let mut found = Vec::new();
        let mut page = Self::candidates(&mut connection, wanted, FAIRNESS_BATCH, None).await.unwrap();
        loop {
            found.extend(page.tasks.iter().map(|row| DB::string(row, "id").unwrap()));
            let Some(last) = page.last else { return found };
            page = Self::candidates(&mut connection, wanted, PAGE, Some(&last)).await.unwrap();
        }
    }

    /// Each lane is sought in the index by its type, build and priority, and by
    /// the time: both when a claim asks where tasks are due and when it reads them.
    async fn require_lane_seeks(&self, wanted: &Wanted<'_>) {
        let mut connection = self.pool.acquire().await.unwrap();
        for after in [None, Self::candidates(&mut connection, wanted, FAIRNESS_BATCH, None).await.unwrap().last] {
            let types = wanted.portions().remove(0);
            let found = wanted.probe::<DB>(&types, after.as_ref()).query::<DB>().fetch_all(&mut *connection).await.unwrap();
            let mut lanes = Lanes::default();
            wanted.found::<DB>(&types, &found, &mut lanes).unwrap();
            let mut statements = wanted.statements::<DB>(&lanes, PAGE, after.as_ref());
            assert_eq!(statements.len(), 1);
            let builds = 1 + usize::from(wanted.build.is_some());
            let reading = statements.remove(0);
            // The probe seeks up to the priority, and the reading up to the time.
            for (statement, expected, columns) in [(&wanted.probe::<DB>(&types, after.as_ref()), types.len() * builds, 7), (&reading, lanes.ready(), 8)] {
                // PostgreSQL uses one plan for all values after a few executions.
                let explains: &[&str] = match DB::NAME { "SQLite" => &["EXPLAIN QUERY PLAN "], "MySQL" => &["EXPLAIN FORMAT=JSON "], _ => &["EXPLAIN ", "EXPLAIN (GENERIC_PLAN) "] };
                for explain in explains {
                    let rows = if explain.contains("GENERIC") {
                        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("{explain}{}", statement.as_str()))).fetch_all(&mut *connection).await.unwrap()
                    } else {
                        let mut statement = statement.clone();
                        statement.prefix(explain);
                        statement.query::<DB>().fetch_all(&mut *connection).await.unwrap()
                    };
                    let lines: Vec<String> = rows.iter().map(|row| DB::string(row, match DB::NAME { "SQLite" => "detail", "MySQL" => "EXPLAIN", _ => "QUERY PLAN" }).unwrap()).collect();
                    let seeks = match DB::NAME {
                        "SQLite" => lines.iter().filter(|line| line.starts_with("SEARCH t USING ") && line.contains(
                            "INDEX dw_workflow_tasks_type (namespace=? AND queue=? AND task_type=? AND status=? AND type=? AND compatibility=? AND priority")).count(),
                        "MySQL" => {
                            let mut parts = Vec::new();
                            mysql_parts(&serde_json::from_str(&lines[0]).unwrap(), &mut parts);
                            parts.iter().filter(|(seeks, sorts)| *seeks >= columns && !sorts).count()
                        }
                        _ => lines.windows(2).filter(|pair| pair[0].contains(" dw_workflow_tasks_type ")
                            && ["type = ", "compatibility", "priority "].iter().all(|part| pair[1].replace(")::text", "").contains(part))).count(),
                    };
                    assert!(expected > 0 && seeks >= expected, "each of the {expected} lanes must be looked up at its own place, {seeks} are: {lines:#?}");
                    assert!(!lines.iter().any(|line| line.contains("Seq Scan on workflow_tasks") || line.starts_with("SCAN t") || line.starts_with("SCAN o")), "{lines:#?}");
                }
            }
        }
    }

    /// No poll would ever find a task without its type.
    async fn require_types(&self) {
        let mut tx = self.begin().await.unwrap();
        let run = DB::string(&Self::query("SELECT id FROM workflow_runs WHERE workflow_type=$1 LIMIT 1").bind("one").fetch_one(&mut *tx).await.unwrap(), "id").unwrap();
        assert!(Self::create_task(&mut tx, &run, "wanted", "activity", json!({"activity_execution_id":"gone"})).await.is_err());
        drop(tx);
        assert!(Self::query("UPDATE workflow_tasks SET type=$1 WHERE workflow_run_id=$2").bind(None::<&str>).bind(&run).execute(&self.pool).await.is_err());
    }

    pub(super) async fn qualify_task_candidates(&self) {
        self.candidate_tasks("wanted").await;
        self.require_types().await;
        let many: Vec<String> = (0..230).map(|index| format!("type-{index}")).chain(["one".to_owned(), "two".to_owned()]).collect();
        for kind in ["workflow", "activity"] {
            for build in [None, Some("build"), Some("other")] {
                for types in [json!(["one"]), json!(["two","one","one"]), json!(["other","One"]), json!(many), json!(["nobody"]), json!([])] {
                    let wanted = self.wanted_tasks("wanted", kind, &types, build, now());
                    let expected = self.plainly_wanted(&wanted).await;
                    let mut found = self.read_pages(&wanted).await;
                    if types == json!(["two","one","one"]) { assert!(expected.len() > FAIRNESS_BATCH, "{kind} {build:?}"); }
                    if types == json!(["nobody"]) || types == json!([]) { assert!(expected.is_empty()); }
                    // Without fairness keys, the order is the queue's.
                    assert_eq!(found, expected, "{kind} {build:?} {} types", wanted.types.len());
                    found.dedup();
                    assert_eq!(found.len(), expected.len());
                }
            }
        }
        for statistics in ["none", "fresh"] {
            if DB::NAME == "PostgreSQL" {
                // It chooses by its statistics, and not by this index before its first
                // automatic ANALYZE or while there is little to read.
                if statistics == "none" { continue; }
                Self::query("INSERT INTO workflow_tasks(id,workflow_run_id,namespace,queue,task_type,status,type,priority,available_at) SELECT 'foreign-'||n,t.workflow_run_id,t.namespace,t.queue,CASE n%2 WHEN 0 THEN 'workflow' ELSE 'activity' END,t.status,t.type,t.priority,t.available_at FROM generate_series(1,5000) n,(SELECT * FROM workflow_tasks WHERE queue=$1 AND type='other' AND status='ready' LIMIT 1) t")
                    .bind("wanted").execute(&self.pool).await.unwrap();
            }
            if statistics == "fresh" {
                Self::query(if DB::NAME == "MySQL" { "ANALYZE TABLE workflow_tasks,workflow_runs" } else { "ANALYZE" }).execute(&self.pool).await.unwrap();
            }
            for kind in ["workflow", "activity"] {
                let types = json!(["one","two","nobody"]);
                self.require_lane_seeks(&self.wanted_tasks("wanted", kind, &types, Some("build"), now())).await;
            }
        }
    }
}

#[tokio::test]
async fn sqlite_reads_the_wanted_tasks_by_their_type() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(dir.path().join("wanted.sqlite").to_str().unwrap()).await.unwrap());
    store.qualify_task_candidates().await;
    store.close().await;
}
