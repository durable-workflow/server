//! Server #1683: the run snapshot's invalidation rules, its debug equality
//! check, and a lint that every write to a cached table is observed.
use super::{backend::Backend, run_snapshot, store::Store};
use serde_json::json;
use std::collections::BTreeMap;

store_methods! {
    /// Each rule against a real transaction. Counts are statements prepared;
    /// a hit prepares none (its debug check is not counted).
    pub(super) async fn qualify_run_snapshot(&self) {
        use super::run_snapshot::RUN_ROW_SQL;
        use super::worker_poll_fence::FENCE_REGISTRATION;
        assert!(run_snapshot::configured(), "these rules need DW_TRANSITION_RUN_SNAPSHOT on");
        let worker = "snapshot-worker";
        self.register(json!({"worker_id":worker,"task_queue":"snapshot","runtime":"php",
            "supported_workflow_types":["snapshot"],"supported_activity_types":[],"process_metrics":{"memory_bytes":1}}),
            &super::QueryTaskConfig::default()).await.unwrap();
        let input = crate::codec::ValueCodec::new().unwrap().encode(&crate::codec::Value::Array(vec![])).unwrap();
        let started = self.start(json!({"workflow_id":"snapshot","workflow_type":"snapshot","task_queue":"snapshot",
            "input":{"codec":"avro","blob":input}}), BTreeMap::new(), None, None).await.unwrap();
        let run_id = started["run_id"].as_str().unwrap();
        let namespace = self.namespace.as_ref();
        let status = |row: &DB::Row| DB::string(row, "status").unwrap();
        let mut tx = self.begin().await.unwrap();

        // The first full read seeds; repeats and narrow reads are answered.
        let (row, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
        let original = status(&row.unwrap());
        assert_eq!(counts.count(RUN_ROW_SQL), 1);
        let (row, counts) = super::sql_counts::measure(async {
            let row = Self::run_row(&mut tx, run_id).await.unwrap();
            let read = Self::transition_run_status(&mut tx, run_id, false).await.unwrap();
            let types = Self::run_columns(&mut tx, run_id, "SELECT workflow_type,workflow_class FROM workflow_runs WHERE id=$1").await.unwrap();
            assert_eq!(DB::string(&types, "workflow_type").unwrap(), "snapshot");
            (row, read)
        }).await;
        assert_eq!((status(&row.0), row.1), (original.clone(), original.clone()));
        assert_eq!(counts.total(), 0, "{:?}", counts.entries());

        // A known status write is patched: the status is answered. Where the
        // backend patches rows, so is the row, which the debug check compares
        // with a fresh read; elsewhere the row is read again.
        let reread = usize::from(!DB::PATCHES_ROWS);
        Self::mark_run_waiting(&mut tx, run_id).await.unwrap();
        let (read, counts) = super::sql_counts::measure(Self::transition_run_status(&mut tx, run_id, false)).await;
        assert_eq!((read.unwrap().as_str(), counts.total()), ("waiting", 0));
        let (row, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
        assert_eq!((status(&row.unwrap()).as_str(), counts.count(RUN_ROW_SQL)), ("waiting", reread));

        // A history write, nested in `append`, is the allocator's: the
        // counter is answered from it, and the row is patched or read again.
        Self::append(&mut tx, run_id, "SideEffectRecorded", json!({"result":null}), None, None).await.unwrap();
        let remembered = *tx.history_sequences.get(run_id).unwrap();
        let (last, counts) = super::sql_counts::measure(Self::run_last_history_sequence(&mut tx, run_id)).await;
        assert_eq!((last.unwrap(), counts.total()), (remembered, 0));
        let (row, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
        assert_eq!(DB::number(&row.unwrap(), "last_history_sequence").unwrap(), remembered);
        assert_eq!(counts.count(RUN_ROW_SQL), reread);
        // A batch allocation too, on a row already patched once.
        Self::allocate_history_sequences(&mut tx, run_id, 2, super::store::now()).await.unwrap();
        let (row, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
        assert_eq!(DB::number(&row.unwrap(), "last_history_sequence").unwrap(), remembered + 2);
        assert_eq!(counts.count(RUN_ROW_SQL), reread);

        // The sticky write sets the owner and expiry, with sub-second time,
        // then clears both. A row the backend cannot patch is dropped.
        let until = chrono::DateTime::from_timestamp_millis(1_798_765_432_109).unwrap();
        for (owner, until) in [(Some(worker), Some(until)), (None, None)] {
            Self::record_run_sticky(&mut tx, run_id, owner, until).await.unwrap();
            let (row, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
            let row = row.unwrap();
            assert_eq!(DB::optional_string(&row, "sticky_worker_id").unwrap().as_deref(), owner);
            assert_eq!(DB::optional_instant(&row, "sticky_until").unwrap(), until);
            assert_eq!(counts.count(RUN_ROW_SQL), reread);
        }

        // So does the time at which a task was handed out.
        let at = super::store::now();
        Self::record_run_handed_out(&mut tx, run_id, at).await.unwrap();
        let (row, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
        assert_eq!(DB::optional_instant(&row.unwrap(), "last_event_at").unwrap().map(super::cooperative::timestamp), Some(super::cooperative::timestamp(at)));
        assert_eq!(counts.count(RUN_ROW_SQL), reread);

        // The write at the end of a completion is patched like the sticky one.
        Self::leave_run_waiting(&mut tx, run_id, remembered).await.unwrap();
        let (row, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
        let row = row.unwrap();
        assert_eq!((status(&row), DB::number(&row, "seen_through").unwrap()), ("waiting".to_owned(), remembered));
        assert_eq!(counts.count(RUN_ROW_SQL), reread);

        // A registration write drops registrations, not run rows.
        Self::query("UPDATE workflow_worker_registrations SET process_metrics=$1 WHERE namespace=$2 AND worker_id=$3")
            .bind(DB::document(&json!({"memory_bytes":2}))).bind(namespace).bind(worker).execute(&mut *tx).await.unwrap();
        let (_, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
        assert_eq!(counts.count(RUN_ROW_SQL), 0);

        // Any other write drops every entry, and the next read sees it.
        Self::query("UPDATE workflow_runs SET business_key=$1 WHERE id=$2").bind("written").bind(run_id).execute(&mut *tx).await.unwrap();
        let (row, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
        assert_eq!(DB::optional_string(&row.unwrap(), "business_key").unwrap().as_deref(), Some("written"));
        assert_eq!(counts.count(RUN_ROW_SQL), 1);

        // A continuation savepoint restores the snapshot it saved: a patched
        // status is undone with the database's. A write inside it drops the
        // restored entries, which are then read again.
        let saved = tx.continuation_savepoint().await.unwrap();
        Self::mark_run_waiting(&mut tx, run_id).await.unwrap();
        tx.rollback_continuation(saved).await.unwrap();
        let (row, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
        assert_eq!((status(&row.unwrap()), counts.total()), ("waiting".to_owned(), 0));
        let saved = tx.continuation_savepoint().await.unwrap();
        Self::query("UPDATE workflow_runs SET business_key=$1 WHERE id=$2").bind("rolled-back").bind(run_id).execute(&mut *tx).await.unwrap();
        assert_eq!(DB::optional_string(&Self::run_row(&mut tx, run_id).await.unwrap(), "business_key").unwrap().as_deref(), Some("rolled-back"));
        tx.rollback_continuation(saved).await.unwrap();
        let (row, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
        assert_eq!(DB::optional_string(&row.unwrap(), "business_key").unwrap().as_deref(), Some("written"));
        assert_eq!(counts.count(RUN_ROW_SQL), 1);

        // A rolled-back poll claim clears it.
        let claim = tx.poll_savepoint().await.unwrap();
        tx.rollback_poll_claim(claim).await.unwrap();
        let (_, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
        assert_eq!(counts.count(RUN_ROW_SQL), 1);

        // The registration row answers every registration read and the
        // incarnation token; a nested registration write drops it.
        let (_, counts) = super::sql_counts::measure(async {
            let row = Self::registration_row(&mut tx, namespace, worker).await.unwrap().unwrap();
            let narrow = Self::registration_columns(&mut tx, namespace, worker,
                "SELECT build_id,sdk_version FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2").await.unwrap().unwrap();
            assert_eq!(DB::optional_string(&narrow, "build_id").unwrap(), DB::optional_string(&row, "build_id").unwrap());
            let token = Self::current_incarnation_token(&mut tx, namespace, worker).await.unwrap();
            assert_eq!(token, DB::optional_string(&row, "incarnation_token").unwrap());
        }).await;
        assert_eq!((counts.count(FENCE_REGISTRATION), counts.total()), (1, 1), "{:?}", counts.entries());
        Self::stamp_workers(&mut tx, namespace, "snapshot", None, "draining", false).await.unwrap();
        let (row, counts) = super::sql_counts::measure(Self::registration_row(&mut tx, namespace, worker)).await;
        assert_eq!(DB::string(&row.unwrap().unwrap(), "status").unwrap(), "draining");
        assert_eq!(counts.count(FENCE_REGISTRATION), 1);
        // No registration is an answer too; the token then reads itself.
        let (_, counts) = super::sql_counts::measure(async {
            assert!(Self::registration_row(&mut tx, namespace, "snapshot-unknown").await.unwrap().is_none());
            assert!(Self::registration_row(&mut tx, namespace, "snapshot-unknown").await.unwrap().is_none());
            assert!(Self::current_incarnation_token(&mut tx, namespace, "snapshot-unknown").await.unwrap().is_none());
        }).await;
        assert_eq!((counts.count(FENCE_REGISTRATION), counts.count(run_snapshot::CURRENT_TOKEN_SQL)), (1, 1));

        // A probe through the run's last sequence that finds nothing answers
        // later probes until an activation is recorded.
        let last = Self::run_last_history_sequence(&mut tx, run_id).await.unwrap();
        let probe = "SELECT 1 FROM dw_sdk_behavior_flag_activations";
        // An earlier cutoff proves nothing about later sequences.
        assert!(!Self::transition_activation_through(&mut tx, run_id, last - 1).await.unwrap());
        assert!(!Self::activation_known_free(&mut tx, run_id));
        let (found, counts) = super::sql_counts::measure(async {
            let first = Self::transition_activation_through(&mut tx, run_id, last).await.unwrap();
            let again = Self::transition_activation_through(&mut tx, run_id, last).await.unwrap();
            (first, again, Self::activation_known_free(&mut tx, run_id))
        }).await;
        assert_eq!((found, counts.count_prefix(probe)), ((false, false, true), 1));
        Self::append(&mut tx, run_id, "SideEffectRecorded", json!({"result":"flagged"}), None, None).await.unwrap();
        let flagged = *tx.history_sequences.get(run_id).unwrap();
        Self::record_sdk_behavior_flag_activation(&mut tx, run_id, flagged).await.unwrap();
        let (found, counts) = super::sql_counts::measure(Self::transition_activation_through(&mut tx, run_id, flagged)).await;
        assert_eq!((found.unwrap(), counts.count_prefix(probe)), (true, 1));
        assert!(!Self::activation_known_free(&mut tx, run_id));
        tx.rollback().await.unwrap();

        // Nothing outlives its transaction, and a transaction without the
        // transition lock never caches.
        let mut tx = self.begin().await.unwrap();
        let (_, counts) = super::sql_counts::measure(Self::run_row(&mut tx, run_id)).await;
        assert_eq!(counts.count(RUN_ROW_SQL), 1);
        tx.rollback().await.unwrap();
        let mut read = self.begin_read().await.unwrap();
        let (_, counts) = super::sql_counts::measure(async {
            Self::run_row(&mut read, run_id).await.unwrap();
            Self::run_row(&mut read, run_id).await.unwrap();
        }).await;
        assert_eq!(counts.count(RUN_ROW_SQL), 2);
        read.rollback().await.unwrap();
    }

    /// A write that bypasses `Store::query` leaves a stale entry, which the
    /// debug equality check refuses to serve.
    pub(super) async fn serve_after_unobserved_write(&self) {
        let input = crate::codec::ValueCodec::new().unwrap().encode(&crate::codec::Value::Array(vec![])).unwrap();
        let started = self.start(json!({"workflow_id":"snapshot-stale","workflow_type":"snapshot","task_queue":"snapshot",
            "input":{"codec":"avro","blob":input}}), BTreeMap::new(), None, None).await.unwrap();
        let run_id = started["run_id"].as_str().unwrap();
        let mut tx = self.begin().await.unwrap();
        Self::run_row(&mut tx, run_id).await.unwrap();
        sqlx::query::<DB>(sqlx::AssertSqlSafe(DB::statement("UPDATE workflow_runs SET business_key='unobserved' WHERE id=$1")))
            .bind(run_id).execute(&mut *tx).await.unwrap();
        Self::run_row(&mut tx, run_id).await.unwrap();
    }
}

#[tokio::test]
async fn sqlite_run_snapshot_follows_its_invalidation_rules() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(directory.path().join("snapshot.sqlite").to_str().unwrap()).await.unwrap());
    store.qualify_run_snapshot().await;
    store.close().await;
}

#[tokio::test]
#[should_panic(expected = "Server #1683 run snapshot served a stale run row")]
async fn sqlite_run_snapshot_debug_check_refuses_a_stale_row() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(directory.path().join("stale.sqlite").to_str().unwrap()).await.unwrap());
    store.serve_after_unobserved_write().await;
}

#[test]
fn writes_to_cached_tables_are_recognized() {
    use sqlx::{MySql, Postgres, Sqlite};
    let writes = |sql: &str| run_snapshot::writes_cached_table::<Sqlite>(sql);
    for sql in [
        "UPDATE workflow_runs SET status='completed' WHERE id=$1",
        "update  workflow_worker_registrations set process_metrics=$1",
        "INSERT INTO dw_worker_registration_incarnations(namespace,worker_id) VALUES ($1,$2)",
        "INSERT INTO dw_sdk_behavior_flag_activations(workflow_run_id,history_sequence) VALUES ($1,$2)",
        "DELETE FROM workflow_runs WHERE namespace=$1",
        "DELETE r FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id WHERE i.namespace=?",
        "UPDATE workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id SET r.status='waiting'",
        "WITH gone AS (DELETE FROM workflow_runs WHERE id=$1 RETURNING id) SELECT id FROM gone",
        "REPLACE INTO workflow_worker_registrations(worker_id) VALUES (?)",
        "ALTER TABLE workflow_worker_registrations DROP COLUMN registration_token",
        "UPDATE workflow_runs SET status='waiting' WHERE id=$1 AND status IN ('pending','running')",
        "UPDATE workflow_runs SET last_history_sequence=$1 WHERE id=$2",
    ] {
        assert!(writes(sql), "{sql}");
    }
    for sql in [
        "SELECT * FROM workflow_runs WHERE id=$1",
        "  select status from workflow_runs where id=$1",
        "UPDATE dw_workflow_turns SET history_end_sequence=(SELECT last_history_sequence FROM workflow_runs WHERE id=$1) WHERE workflow_run_id=$2",
        "INSERT INTO workflow_run_summaries(id) SELECT id FROM workflow_runs WHERE id=$1",
        "DELETE FROM workflow_tasks WHERE workflow_run_id IN (SELECT id FROM workflow_runs WHERE namespace=$1)",
        "UPDATE workflow_runs_archive SET x=1",
        run_snapshot::RUN_WAITING_SQL,
        run_snapshot::RUN_STICKY_SQL,
        run_snapshot::RUN_HANDED_OUT_SQL,
    ] {
        assert!(!writes(sql), "{sql}");
    }
    // Each write drops only the entries its tables answer for: run rows,
    // registrations with their incarnation token, or activation probes.
    let kinds = |sql: &str| run_snapshot::written_kinds::<Sqlite>(sql);
    for (sql, expected) in [
        ("UPDATE workflow_runs SET status='completed' WHERE id=$1", [true, false, false]),
        ("UPDATE workflow_worker_registrations SET process_metrics=$1 WHERE namespace=$2 AND worker_id=$3", [false, true, false]),
        ("INSERT INTO dw_worker_registration_incarnations(namespace,worker_id) VALUES ($1,$2)", [false, true, false]),
        ("INSERT INTO dw_sdk_behavior_flag_activations(workflow_run_id,history_sequence) VALUES ($1,$2)", [false, false, true]),
        ("UPDATE workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id SET r.status='waiting'", [true, false, false]),
        ("WITH gone AS (DELETE FROM workflow_runs WHERE id=$1 RETURNING id) INSERT INTO dw_sdk_behavior_flag_activations(workflow_run_id) SELECT id FROM gone", [true, false, true]),
        ("ALTER TABLE workflow_worker_registrations DROP COLUMN registration_token", [false, true, false]),
        ("TRUNCATE workflow_runs, dw_worker_registration_incarnations", [true, true, false]),
        ("SELECT * FROM workflow_runs WHERE id=$1", [false, false, false]),
    ] {
        assert_eq!(kinds(sql), expected, "{sql}");
    }
    // Each backend's allocator statements are known writes on that backend.
    assert!(!writes(Sqlite::HISTORY_ADVANCE_SQL) && !writes(Sqlite::HISTORY_BATCH_ADVANCE_SQL));
    assert!(!run_snapshot::writes_cached_table::<Postgres>(Postgres::HISTORY_ADVANCE_SQL));
    assert!(!run_snapshot::writes_cached_table::<MySql>(MySql::HISTORY_BATCH_ADVANCE_SQL));
    assert!(run_snapshot::writes_cached_table::<Sqlite>(MySql::HISTORY_ADVANCE_SQL), "another backend's text is not this one's");
}

/// Every production statement that writes a cached table is prepared through
/// a wrapper that observes it (`Store::query`, `Store::scalar`, takeover's
/// `query`), so the snapshot hears of it. Each known write runs only where it
/// is patched. Test code may write directly: the debug check catches it.
#[test]
fn every_cached_table_write_is_observed() {
    use sqlx::{MySql, Postgres, Sqlite};
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    let mut pending = vec![root.clone()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs")
                && !path.to_string_lossy().ends_with("_tests.rs")
            {
                let source = std::fs::read_to_string(&path).unwrap();
                // A file's trailing `mod tests` is test code.
                let production = match regex_lite::Regex::new(r"\n#\[cfg\(test\)\]\s*\nmod tests\b").unwrap().find(&source) {
                    Some(tests) => source[..tests.start()].to_owned(),
                    None => source,
                };
                files.push((path.strip_prefix(&root).unwrap().to_string_lossy().into_owned(), production));
            }
        }
    }
    files.sort();
    // Reviewed: statements kept in data and prepared elsewhere through
    // `Store::query`, or test-only code outside a `mod tests`.
    const REVIEWED: &[(&str, &str)] = &[
        // `NATIVE_CLEANUP`, each prepared by `Self::query(sql)`.
        ("runtime/namespace_cleanup.rs", "DELETE FROM dw_worker_registration_incarnations WHERE namespace=$1"),
        // `Count` fields, prepared by `Self::query(count.set)` and `count.clear`.
        ("runtime/worker_management.rs", "UPDATE workflow_worker_registrations SET "),
        // The history writer inventory's own fixtures, which are never executed.
        ("runtime/history_writer_inventory.rs", ""),
    ];
    let literal = regex_lite::Regex::new(r#""(?:[^"\\]|\\.)*""#).unwrap();
    let statement = regex_lite::Regex::new(r"(?i)^\s*(?:update|insert|delete|replace|with)\b").unwrap();
    let wrapped = regex_lite::Regex::new(r"(?:Self::|Store::<[^>]*>::|super::store::Store::<[^>]*>::|\b)(?:query|scalar)(?:::<DB>)?\(\s*$").unwrap();
    let raw = regex_lite::Regex::new(r"sqlx::\w+\(\s*(?:sqlx::)?(?:AssertSqlSafe\()?\s*$").unwrap();
    let constant = regex_lite::Regex::new(r"const\s+([A-Z_0-9]+)\s*:\s*&(?:'static\s+)?str\s*=\s*$").unwrap();
    let observed = |before: &str| wrapped.is_match(before) && !raw.is_match(before);
    let tail = |text: &str, end: usize| text[end.saturating_sub(200)..end].to_owned();
    let mut unobserved = Vec::new();
    for (path, source) in &files {
        for found in literal.find_iter(source) {
            let sql = &found.as_str()[1..found.as_str().len() - 1];
            if !statement.is_match(sql) || !(run_snapshot::writes_cached_table::<Sqlite>(sql)
                && run_snapshot::writes_cached_table::<Postgres>(sql) && run_snapshot::writes_cached_table::<MySql>(sql))
            {
                continue;
            }
            if REVIEWED.iter().any(|(file, prefix)| path == file && sql.starts_with(prefix)) {
                continue;
            }
            let before = tail(source, found.start());
            if observed(&before) {
                continue;
            }
            // A named statement: every use must be observed.
            if let Some(name) = constant.captures(&before).map(|captures| captures[1].to_owned()) {
                let usage = regex_lite::Regex::new(&format!(r"(?:\w+::)*\b{name}\b")).unwrap();
                let mut uses = 0;
                for (other, text) in &files {
                    for used in usage.find_iter(text) {
                        let before = tail(text, used.start());
                        if before.trim_end().ends_with("const") || before.ends_with("const ") {
                            continue;
                        }
                        uses += 1;
                        // Another constant may name it, such as `Backend`'s.
                        let renamed = constant.captures(&before).map(|captures| captures[1].to_owned());
                        if !observed(&before) && renamed.is_none() {
                            unobserved.push(format!("{other}: {name} prepared without Store::query"));
                        }
                    }
                }
                assert!(uses > 0, "{path}: {name} is never used");
                continue;
            }
            let line = source[..found.start()].lines().count();
            unobserved.push(format!("{path}:{line}: {}", &sql[..sql.len().min(100)]));
        }
    }
    assert!(unobserved.is_empty(), "writes to run snapshot tables that bypass Store::query: {unobserved:#?}");

    // Known writes run only where the snapshot is patched for them.
    for (path, source) in &files {
        if path != "runtime/run_snapshot.rs" {
            assert!(!source.contains(&format!("\"{}\"", run_snapshot::RUN_WAITING_SQL)), "{path}: use Store::mark_run_waiting");
            assert!(!source.contains("RUN_WAITING_SQL"), "{path}: use Store::mark_run_waiting");
            assert!(!source.contains(&format!("\"{}\"", run_snapshot::RUN_LEFT_WAITING_SQL)), "{path}: use Store::leave_run_waiting");
            assert!(!source.contains("RUN_LEFT_WAITING_SQL"), "{path}: use Store::leave_run_waiting");
            assert!(!source.contains(&format!("\"{}\"", run_snapshot::RUN_STICKY_SQL)), "{path}: use Store::record_run_sticky");
            assert!(!source.contains("RUN_STICKY_SQL"), "{path}: use Store::record_run_sticky");
            assert!(!source.contains("RUN_HANDED_OUT_SQL"), "{path}: use Store::record_run_handed_out");
        }
        if !matches!(path.as_str(), "runtime/run_snapshot.rs" | "runtime/backend.rs" | "runtime/store.rs") {
            assert!(!source.contains("HISTORY_ADVANCE_SQL") && !source.contains("HISTORY_BATCH_ADVANCE_SQL"),
                "{path}: allocate history sequences through the allocator, which remembers them");
        }
    }
    let store = &files.iter().find(|(path, _)| path == "runtime/store.rs").unwrap().1;
    for name in ["HISTORY_ADVANCE_SQL", "HISTORY_BATCH_ADVANCE_SQL"] {
        for (index, _) in store.match_indices(&format!("DB::{name}")) {
            let function = store[..index].rfind("async fn ").map(|start| &store[start + 9..]).unwrap();
            assert!(function.starts_with("advance_history_sequence"), "store.rs: {name} outside the allocator");
        }
    }
}
