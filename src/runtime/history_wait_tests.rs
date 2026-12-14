//! Server #1683: what a held history long poll reads while it waits.
use super::{RuntimeError, sql_counts, store::{HISTORY_PROBE_BATCH_SQL, Store}};
use futures_util::future::join_all;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

/// A held poll's own read of its run.
const OWN_READ: &str = "SELECT last_history_sequence FROM workflow_runs WHERE id=$1 AND workflow_instance_id=$2 AND namespace=$3";
/// More runs than one shared statement holds.
const RUNS: usize = 40;

fn events(page: &Value) -> usize {
    page["events"].as_array().unwrap().len()
}

store_methods! {
    pub(super) async fn qualify_shared_history_reads(&self) {
        use crate::codec::{Value as Payload, ValueCodec};
        let blob = ValueCodec::new().unwrap().encode(&Payload::Array(vec![])).unwrap();
        let mut runs = Vec::new();
        for index in 0..RUNS {
            let workflow_id = format!("held-history-{index}");
            let started = self.start(json!({"workflow_id":workflow_id, "workflow_type":"probe", "task_queue":"held-history",
                "input":{"codec":"avro","blob":blob}}), Default::default(), None, None).await.unwrap();
            let run_id = started["run_id"].as_str().unwrap().to_owned();
            let row = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1")
                .bind(run_id.as_str()).fetch_one(&self.pool).await.unwrap();
            runs.push((workflow_id, run_id, DB::number(&row, "last_history_sequence").unwrap()));
        }

        // Idle polls read their own run once. After that one shared read a
        // second covers them all, and the deadline reads nothing more.
        let turns = self.history_wakes.timed_turns();
        let begun = Instant::now();
        let polls = runs.iter().map(|(workflow, run, last)| self.history(workflow, run, *last, 100, 2));
        let (pages, counts) = sql_counts::measure(join_all(polls)).await;
        assert!(begun.elapsed() >= Duration::from_secs(2), "every idle poll waits out its deadline");
        for page in pages {
            assert_eq!(events(&page.unwrap()), 0);
        }
        let batches = RUNS.div_ceil(32);
        assert_eq!(counts.count(OWN_READ), RUNS, "{:#?}", counts.entries());
        // One or two rounds, depending on how far apart the polls began.
        let shared = counts.count(HISTORY_PROBE_BATCH_SQL);
        assert!((batches..=3 * batches).contains(&shared), "{shared} shared reads: {:#?}", counts.entries());
        // Each poll's timer asks for the shared read about once a second;
        // a poll handed back its own read again must not spin.
        let turns = self.history_wakes.timed_turns() - turns;
        assert!(turns <= 3 * RUNS, "{turns} timed turns");

        let (workflow, run, last) = &runs[0];
        // A commit on this node that allocates a sequence answers the poll
        // without another read of the run.
        let commit = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let mut tx = self.begin().await.unwrap();
            Self::append(&mut tx, run, "SignalReceived", json!({"signal_name":"held"}), None, None).await.unwrap();
            tx.commit().await.unwrap();
        };
        let begun = Instant::now();
        let ((page, ()), counts) = sql_counts::measure(async {
            tokio::join!(self.history(workflow, run, *last, 100, 10), commit)
        }).await;
        let page = page.unwrap();
        assert_eq!(events(&page), 1, "after {:?}: {page}", begun.elapsed());
        assert_eq!(page["events"][0]["sequence"], last + 1, "{page}");
        assert_eq!(counts.count(OWN_READ), 1, "{:#?}", counts.entries());
        let last = last + 1;

        // A commit on this node that changes the run without a sequence makes
        // the poll read the run itself, and it keeps waiting.
        let commit = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let mut tx = self.begin().await.unwrap();
            tx.summary_changed(run);
            tx.commit().await.unwrap();
        };
        // Three seconds: after its own read, the poll's timer takes a shared
        // read and then comes back while that read is still the last one.
        let turns = self.history_wakes.timed_turns();
        let ((page, ()), counts) = sql_counts::measure(async {
            tokio::join!(self.history(workflow, run, last, 100, 3), commit)
        }).await;
        assert_eq!(events(&page.unwrap()), 0);
        assert_eq!(counts.count(OWN_READ), 2, "{:#?}", counts.entries());
        let turns = self.history_wakes.timed_turns() - turns;
        assert!(turns <= 3, "{turns} timed turns");

        // A commit made through another node's store on the same database
        // wakes nothing here. The shared timed read sees it, well before the
        // poll's deadline.
        let elsewhere = Store::<DB>::new(self.pool.clone());
        let begun = Instant::now();
        let commit = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let mut tx = elsewhere.begin().await.unwrap();
            Self::append(&mut tx, run, "SignalReceived", json!({"signal_name":"elsewhere"}), None, None).await.unwrap();
            tx.commit().await.unwrap();
        };
        let ((page, ()), counts) = sql_counts::measure(async {
            tokio::join!(self.history(workflow, run, last, 100, 10), commit)
        }).await;
        let page = page.unwrap();
        assert!(begun.elapsed() < Duration::from_secs(6), "the shared read follows within its interval");
        assert_eq!(page["events"][0]["sequence"], last + 1, "{page}");
        assert_eq!(counts.count(OWN_READ), 1, "{:#?}", counts.entries());
        assert!(counts.count(HISTORY_PROBE_BATCH_SQL) >= 1);
        let last = last + 1;

        // A run the shared read no longer finds is read directly, which
        // refuses it before the deadline, as the poll's own timed read did.
        let other = &runs[1];
        let begun = Instant::now();
        let removed = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            Self::query("DELETE FROM workflow_runs WHERE id=$1").bind(other.1.as_str()).execute(&self.pool).await.unwrap();
        };
        let ((result, ()), counts) = sql_counts::measure(async {
            tokio::join!(self.history(&other.0, &other.1, other.2, 100, 10), removed)
        }).await;
        assert!(matches!(result, Err(RuntimeError::Refused { reason: "run_not_found", .. })), "{result:?}");
        assert!(begun.elapsed() < Duration::from_secs(6));
        assert_eq!(counts.count(OWN_READ), 2, "{:#?}", counts.entries());

        // A poll whose run already has the next event answers on its own read.
        let (page, counts) = sql_counts::measure(self.history(workflow, run, last - 1, 100, 5)).await;
        assert_eq!(events(&page.unwrap()), 1);
        assert_eq!(counts.count(OWN_READ), 1);
        assert_eq!(counts.count(HISTORY_PROBE_BATCH_SQL), 0);
    }
}

#[tokio::test]
async fn sqlite_held_history_polls_share_their_timed_reads() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(directory.path().join("history.sqlite").to_str().unwrap()).await.unwrap());
        store.qualify_shared_history_reads().await;
        store.close().await;
    }).await.expect("bounded SQLite shared history read qualification");
}
