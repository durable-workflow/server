//! Server #1683: run summaries projected after the transition commits
//! (`DW_ASYNC_RUN_SUMMARY`). The qualifications defer the summaries of the
//! store they are given, whatever its backend or environment; production
//! defers them only on MySQL, MariaDB and PostgreSQL. Every comparison is
//! against the inline projection of the same committed state, byte for byte.
use super::async_run_summary::{Projected, RunSummaries};
use super::continuation_v2_tests::{SeededTurn, fixture_polling};
use super::transaction::Transaction;
use super::{continuation_v2, store::Store};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::{collections::BTreeMap, sync::Arc, time::Duration};

const DECISIVE: Duration = Duration::from_secs(20);

store_methods! {
    /// This store with its run summaries deferred; with `paused`, its
    /// projector is held back, as a crash after `COMMIT` would leave it.
    fn deferring(&self, paused: bool) -> Self {
        let mut store = self.in_namespace(&self.namespace);
        let summaries = RunSummaries::new(true);
        summaries.paused.store(paused, Ordering::SeqCst);
        store.run_summaries = Arc::new(summaries);
        store
    }

    /// `seed_v2_turn` for a run no build pins: a pinned run has no
    /// projected liveness summary at all, which would make every
    /// comparison here trivially equal.
    async fn seed_unpinned_turn(&self, workflow: &str) -> SeededTurn {
        use crate::codec::{Value as Payload, ValueCodec};
        let codec = ValueCodec::new().unwrap();
        let empty = json!({"codec":"avro","blob":codec.encode(&Payload::Array(vec![])).unwrap()});
        // Started before any worker registers, so no build pins the run.
        self.start(json!({"workflow_id":workflow,"workflow_type":"echo","task_queue":workflow,"input":empty}),
            BTreeMap::new(), None, None).await.unwrap();
        let entry = json!({"supported":true,"minimum_protocol_version":"1.18"});
        self.register(json!({"worker_id":workflow,"task_queue":workflow,"runtime":"php","build_id":"build-1",
            "supported_workflow_types":["echo"],"supported_activity_types":["activity"],
            "capabilities":["sticky_execution","sticky_history_suffix"],
            "capability_manifest":{"local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
                "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},"sticky_execution":entry,
                "sticky_history_suffix":{"supported":true,"minimum_protocol_version":"1.18","version":1}}}),
            &super::QueryTaskConfig::default(), Some("1.20")).await.unwrap();
        let task = self.poll(json!({"worker_id":workflow,"task_queue":workflow,"timeout_seconds":0}), "workflow", "1.20")
            .await.unwrap()["task"].clone();
        assert_eq!(task["workflow_id"], workflow);
        let commands = json!([{"type":"schedule_activity","activity_type":"activity","arguments":empty}]);
        let sticky = |task: &Value, through: &Value| json!({"worker_id":workflow,"workflow_id":task["workflow_id"],
            "run_id":task["run_id"],"build_id":"build-1","ttl_seconds":300,"history_last_sequence":through});
        let seeded = self.complete_or_checkpoint(task["task_id"].as_str().unwrap(), json!({"lease_owner":workflow,
            "workflow_task_attempt":task["workflow_task_attempt"],"commands":commands,
            "sticky_cache":sticky(&task, &task["history_last_sequence"]),"continuation_tail":{"version":2},
            "activity_poll":{"worker_id":workflow,"task_queue":workflow,"poll_request_id":format!("{workflow}-seed"),"timeout_seconds":0}}),
            Arc::new(tokio::sync::Semaphore::new(1)), Default::default(), None, fixture_polling(), Default::default(), None, None).await.unwrap();
        let activity = seeded["activity_poll"]["answer"]["task"].clone();
        assert!(activity["task_id"].is_string(), "{seeded}");
        let last = Self::query("SELECT id,sequence FROM workflow_history_events WHERE workflow_run_id=$1 ORDER BY sequence DESC LIMIT 1")
            .bind(activity["run_id"].as_str().unwrap()).fetch_one(&self.pool).await.unwrap();
        let through = json!(DB::number(&last, "sequence").unwrap());
        let continuation = json!({"version":2,"history_through_sequence":through,
            "history_last_event_id":DB::string(&last, "id").unwrap(),
            "sticky_cache":sticky(&activity, &through),"commands":[{"type":"schedule_activity","activity_type":"activity","arguments":empty}]});
        let request = continuation_v2::parse(Some(&continuation)).unwrap();
        let body = json!({"lease_owner":workflow,"activity_attempt_id":activity["activity_attempt_id"],"result":empty,
            "workflow_poll":{"worker_id":workflow,"task_queue":workflow,"poll_request_id":format!("{workflow}-workflow"),"timeout_seconds":0},
            "activity_poll":{"worker_id":workflow,"task_queue":workflow,"poll_request_id":format!("{workflow}-activity"),"timeout_seconds":0},
            "continuation":continuation});
        let mut command = json!({"lease_owner":workflow,"workflow_task_attempt":1,"commands":request.commands,
            "sticky_cache":request.sticky_cache,"continuation_tail":{"version":2}});
        command["activity_poll"] = body["activity_poll"].clone();
        SeededTurn { task_id: activity["task_id"].as_str().unwrap().to_owned(), run_id: activity["run_id"].as_str().unwrap().to_owned(),
            body, command }
    }

    /// One v2 continuation (the hot path): the activity result, the
    /// carried workflow claim, its commands and the carried activity claim.
    async fn deferred_v2_step(&self, seed: SeededTurn) -> Value {
        let request = continuation_v2::parse(seed.body.get("continuation")).unwrap();
        let result = super::envelope(&seed.body, "result").unwrap();
        let answer = self.complete_activity_continuation_v2(&seed.task_id, seed.body, request, None, result, seed.command,
            Default::default(), Arc::new(tokio::sync::Semaphore::new(1)), None, fixture_polling(), Default::default())
            .await.unwrap();
        assert_eq!(answer["continuation"]["outcome"], "accepted", "{answer}");
        answer
    }

    /// The stored summary row, every column.
    async fn stored_summary(&self, run_id: &str) -> Option<String> {
        let mut tx = self.begin_read().await.unwrap();
        let stored = Self::projection_snapshot(&mut tx, run_id).await.unwrap();
        tx.rollback().await.unwrap();
        stored
    }

    /// The row the inline projection writes for the committed state now.
    async fn inline_summary(&self, run_id: &str) -> Option<String> {
        let mut tx = self.begin().await.unwrap();
        Self::project_run_summary(&mut tx, run_id).await.unwrap();
        let inline = Self::projection_snapshot(&mut tx, run_id).await.unwrap();
        tx.rollback().await.unwrap();
        inline
    }

    async fn outbox_rows(&self, run_id: &str) -> i64 {
        Self::scalar("SELECT COUNT(*) FROM dw_run_summary_outbox WHERE run_id=$1")
            .bind(run_id).fetch_one(&self.pool).await.unwrap()
    }

    async fn history_events(&self, run_id: &str) -> i64 {
        Self::scalar("SELECT COUNT(*) FROM workflow_history_events WHERE workflow_run_id=$1")
            .bind(run_id).fetch_one(&self.pool).await.unwrap()
    }

    async fn projected_history_events(&self, run_id: &str) -> i64 {
        let row = Self::query("SELECT history_event_count FROM workflow_run_summaries WHERE id=$1")
            .bind(run_id).fetch_one(&self.pool).await.unwrap();
        DB::number(&row, "history_event_count").unwrap()
    }

    async fn project_now(&self, run_id: &str) -> Projected {
        let outcomes = Self::project_outbox_runs(&self.pool, self.history_budget, &[run_id.to_owned()]).await.unwrap();
        outcomes[0]
    }

    /// Transitions write an outbox row instead of the summary, and the
    /// projection of each row is the inline projection of its state: after
    /// the start, claims and completion of a seeded turn, and after a v2
    /// continuation with its carried claims.
    pub(super) async fn qualify_async_run_summary_equivalence(&self) {
        let store = self.deferring(true);
        let seed = store.seed_unpinned_turn("rsum-equivalence").await;
        let run = seed.run_id.clone();
        assert!(store.outbox_rows(&run).await > 0, "the transitions deferred their summary");
        assert_eq!(store.stored_summary(&run).await, None, "no summary was written under the writer lock");
        assert_eq!(store.project_now(&run).await, Projected::Applied);
        let inline = store.inline_summary(&run).await;
        assert!(inline.is_some());
        assert_eq!(store.stored_summary(&run).await, inline);
        assert_eq!(store.outbox_rows(&run).await, 0, "an applied version clears its rows");
        assert_eq!(store.project_now(&run).await, Projected::Current);

        let before = store.stored_summary(&run).await;
        store.deferred_v2_step(seed).await;
        assert_eq!(store.outbox_rows(&run).await, 1, "one row per run per transition");
        assert_eq!(store.stored_summary(&run).await, before, "the continuation left the summary to the projector");
        assert_eq!(store.project_now(&run).await, Projected::Applied);
        assert_eq!(store.stored_summary(&run).await, store.inline_summary(&run).await);
        assert_ne!(store.stored_summary(&run).await, before);
        assert_eq!(store.outbox_rows(&run).await, 0);
    }

    /// A crash between a transition's `COMMIT` and its projection: the
    /// outbox rows are durable, and a fresh node's first sweep projects
    /// them. Later sweeps take only rows that survived a whole interval,
    /// so they do not race the live projector for fresh ones.
    pub(super) async fn qualify_async_run_summary_repair(&self) {
        let crashed = self.deferring(true);
        let seed = crashed.seed_unpinned_turn("rsum-crash").await;
        let run = seed.run_id.clone();
        assert!(crashed.outbox_rows(&run).await > 0);
        assert_ne!(crashed.stored_summary(&run).await, crashed.inline_summary(&run).await, "the summary is stale before repair");

        let restarted = self.deferring(false);
        assert!(restarted.run_summaries.sweep_due(), "the first tick after start sweeps");
        assert!(restarted.sweep_run_summary_outbox().await.unwrap() >= 1);
        assert!(!restarted.run_summaries.sweep_due(), "then once per interval");
        assert_eq!(restarted.outbox_rows(&run).await, 0);
        assert_eq!(restarted.stored_summary(&run).await, restarted.inline_summary(&run).await);

        // A row committed after the previous sweep is left to the live
        // projector for one interval, then swept. SQLite reuses the ids of
        // deleted rows, so only the backends that honour the setting, whose
        // ids never repeat, can tell a fresh row from a surviving one.
        crashed.deferred_v2_step(seed).await;
        if DB::NAME != "SQLite" {
            assert_eq!(restarted.sweep_run_summary_outbox().await.unwrap(), 0, "a fresh row waits one interval");
            assert_eq!(restarted.outbox_rows(&run).await, 1);
        }
        assert_eq!(restarted.sweep_run_summary_outbox().await.unwrap(), 1, "a row that survived an interval is swept");
        assert_eq!(restarted.outbox_rows(&run).await, 0);
        assert_eq!(restarted.stored_summary(&run).await, restarted.inline_summary(&run).await);

        // With the switch off, the ticks sweep until nothing is left.
        let off = self.clone_with_summaries(RunSummaries::new(false));
        let mut queued = Vec::new();
        for index in 0..70 {
            let started = off.start(json!({"workflow_id":format!("queued-{index}"),"workflow_type":"echo","task_queue":"queued","input":{"codec":"avro","blob":"wwHioz3/VYAiNwwA"}}),
                BTreeMap::new(), None, None).await.unwrap();
            queued.push(started["run_id"].as_str().unwrap().to_owned());
        }
        Self::query("DELETE FROM workflow_run_summaries").execute(&self.pool).await.unwrap();
        for run in queued.iter().map(String::as_str).chain(["a-run-that-is-gone"]) {
            Self::query("INSERT INTO dw_run_summary_outbox(run_id) VALUES ($1)").bind(run).execute(&self.pool).await.unwrap();
        }
        assert!(off.run_summaries.sweep_due());
        assert_eq!(off.sweep_run_summary_outbox().await.unwrap(), 64, "one tick takes a part");
        assert!(off.run_summaries.sweep_due());
        assert_eq!(off.sweep_run_summary_outbox().await.unwrap(), 7);
        assert!(!off.run_summaries.sweep_due());
        for run in &queued {
            assert_eq!(off.outbox_rows(run).await, 0);
            assert!(off.stored_summary(run).await.is_some());
            assert_eq!(off.stored_summary(run).await, off.inline_summary(run).await);
        }
    }

    fn clone_with_summaries(&self, summaries: RunSummaries<DB>) -> Self {
        let mut store = self.in_namespace(&self.namespace);
        store.run_summaries = Arc::new(summaries);
        store
    }

    /// The live projector: each commit queues its runs, the projector
    /// applies them, and a reader on this node that settles first reads
    /// the projected row. With group commit, runs are queued only after
    /// the group's `COMMIT`.
    pub(super) async fn qualify_async_run_summary_projector(&self) {
        for grouped in [false, true] {
            let mut store = self.deferring(false);
            if grouped {
                store.grouped_transitions = Some(Arc::default());
            }
            let name = if grouped { "rsum-projector-grouped" } else { "rsum-projector" };
            let seed = store.seed_unpinned_turn(name).await;
            let run = seed.run_id.clone();
            tokio::time::timeout(DECISIVE, store.run_summary_settled(&run)).await.unwrap();
            assert_eq!(store.stored_summary(&run).await, store.inline_summary(&run).await, "grouped={grouped}");
            store.deferred_v2_step(seed).await;
            tokio::time::timeout(DECISIVE, store.run_summaries_settled()).await.unwrap();
            assert_eq!(store.stored_summary(&run).await, store.inline_summary(&run).await, "grouped={grouped}");
            assert_eq!(store.outbox_rows(&run).await, 0, "grouped={grouped}");
        }
    }

    /// Out-of-order application. Projector P1 reads the run at version 1
    /// and is held before its write; a transition commits version 2 and
    /// P2 projects it; then P1 writes. With the guard, P1 is superseded and
    /// the summary keeps version 2's history count. Returns P1's outcome
    /// and whether the stored summary is still the inline one.
    async fn async_run_summary_out_of_order(&self, name: &str, guard_off: bool) -> (Projected, bool) {
        use crate::codec::{Value as Payload, ValueCodec};
        let store = self.deferring(true);
        let seed = store.seed_unpinned_turn(name).await;
        let run = seed.run_id.clone();
        assert_eq!(store.project_now(&run).await, Projected::Applied);
        // Version 1: the continuation, which also leases the next activity.
        let answer = store.deferred_v2_step(seed).await;
        let activity = answer["activity_poll"]["answer"]["task"].clone();
        assert!(activity["task_id"].is_string(), "{answer}");

        let gate = Arc::new(super::commit_handoff_tests::CommitGate { entered: Default::default(), resume: Default::default() });
        let inner = store.pool.begin_with(DB::ASYNC_SUMMARY_BEGIN.unwrap_or(DB::READ_SNAPSHOT_BEGIN)).await.unwrap();
        let mut first = Transaction::new(inner, store.history_budget, Default::default(), None, None);
        first.summary_gate = Some(gate.clone());
        first.summary_guard_off = guard_off;
        let held_run = run.clone();
        let held = tokio::spawn(async move {
            let outcome = Store::<DB>::project_outbox_run(&mut first, &held_run).await;
            first.commit().await.unwrap();
            outcome.unwrap()
        });
        tokio::time::timeout(DECISIVE, gate.entered.notified()).await.expect("P1 read version 1");
        let stale = store.history_events(&run).await;

        // Version 2: the activity's completion adds history.
        let codec = ValueCodec::new().unwrap();
        let empty = json!({"codec":"avro","blob":codec.encode(&Payload::Array(vec![])).unwrap()});
        let body = json!({"lease_owner":name, "activity_attempt_id":activity["activity_attempt_id"], "result":empty});
        let completed = store.complete_activity(activity["task_id"].as_str().unwrap(), body, None, fixture_polling()).await.unwrap();
        assert_eq!(completed["recorded"], true, "{completed}");
        assert!(store.history_events(&run).await > stale);
        assert_eq!(store.project_now(&run).await, Projected::Applied, "P2 applies version 2");
        assert_eq!(store.projected_history_events(&run).await, store.history_events(&run).await);

        gate.resume.notify_one();
        let outcome = tokio::time::timeout(DECISIVE, held).await.expect("P1 finished").unwrap();
        let current = store.stored_summary(&run).await == store.inline_summary(&run).await;
        if current {
            assert_eq!(store.projected_history_events(&run).await, store.history_events(&run).await);
        } else {
            assert_eq!(store.projected_history_events(&run).await, stale, "the stale version overwrote the newer one");
        }
        (outcome, current)
    }

    /// The guard discards a superseded projection, and the same scenario
    /// with the guard turned off ends with the stale summary: the
    /// qualification catches a broken guard.
    pub(super) async fn qualify_async_run_summary_out_of_order(&self) {
        assert_eq!(self.async_run_summary_out_of_order("rsum-ordered", false).await, (Projected::Superseded, true));
        assert_eq!(self.async_run_summary_out_of_order("rsum-unguarded", true).await, (Projected::Applied, false),
            "without the guard the older projection wins, so this qualification would fail");
    }

    /// Retention deletes a run whose summary is being computed. The
    /// projection ends without an error, and leaves nothing to try again.
    pub(super) async fn qualify_async_run_summary_of_a_deleted_run(&self) {
        let store = self.deferring(true);
        let run = store.seed_unpinned_turn("rsum-deleted").await.run_id;
        let gate = Arc::new(super::commit_handoff_tests::CommitGate { entered: Default::default(), resume: Default::default() });
        let inner = store.pool.begin_with(DB::ASYNC_SUMMARY_BEGIN.unwrap()).await.unwrap();
        let mut tx = Transaction::new(inner, store.history_budget, Default::default(), None, None);
        tx.summary_gate = Some(gate.clone());
        let held_run = run.clone();
        let held = tokio::spawn(async move {
            let outcome = Store::<DB>::project_outbox_run(&mut tx, &held_run).await;
            tx.commit().await.unwrap();
            outcome
        });
        tokio::time::timeout(DECISIVE, gate.entered.notified()).await.expect("the run was read");
        for sql in ["DELETE FROM workflow_instances WHERE current_run_id=$1", "DELETE FROM workflow_runs WHERE id=$1"] {
            assert_eq!(DB::affected(Self::query(sql).bind(&run).execute(&store.pool).await.unwrap()), 1, "{sql}");
        }
        gate.resume.notify_one();
        assert_eq!(tokio::time::timeout(DECISIVE, held).await.unwrap().unwrap().unwrap(), Projected::Applied);
        assert_eq!(store.stored_summary(&run).await, None);
        assert_eq!(store.outbox_rows(&run).await, 0);
    }

    pub(super) async fn qualify_async_run_summary(&self) {
        self.qualify_async_run_summary_equivalence().await;
        self.qualify_async_run_summary_repair().await;
        self.qualify_async_run_summary_projector().await;
        self.qualify_async_run_summary_out_of_order().await;
        self.qualify_async_run_summary_of_a_deleted_run().await;
    }
}

#[tokio::test]
async fn sqlite_async_run_summary() {
    // SQLite ignores the setting in production. Its serialized writes still
    // run every sequential qualification; the out-of-order one needs a
    // reader that can write after a later commit, which needs MySQL,
    // MariaDB or PostgreSQL.
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("async-run-summary.sqlite");
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(file.to_str().unwrap()).await.unwrap());
    store.qualify_async_run_summary_equivalence().await;
    store.qualify_async_run_summary_repair().await;
    store.qualify_async_run_summary_projector().await;
    store.close().await;
}

#[test]
fn async_run_summary_is_off_by_default_and_ignored_by_sqlite() {
    use super::backend::Backend;
    assert!(<sqlx::Sqlite as Backend>::ASYNC_SUMMARY_BEGIN.is_none());
    assert!(<sqlx::Postgres as Backend>::ASYNC_SUMMARY_BEGIN.unwrap().contains("READ COMMITTED"));
    assert!(<sqlx::MySql as Backend>::ASYNC_SUMMARY_BEGIN.unwrap().contains("READ COMMITTED"));
    assert!(!RunSummaries::<sqlx::Sqlite>::new(false).enabled());
    assert!(crate::config_audit::NATIVE_HONORED.iter().any(|setting| setting.name == "DW_ASYNC_RUN_SUMMARY"));
    let source = include_str!("async_run_summary.rs");
    assert!(source.contains(r#"std::env::var("DW_ASYNC_RUN_SUMMARY")"#), "the paired harness looks for this read");
}
