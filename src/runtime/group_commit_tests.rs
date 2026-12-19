//! Server #1683: MySQL group commit across its joinable kinds, with its
//! failure isolation, retries alone, fencing and wakes. The qualifications
//! turn grouping on for the store they are given, so every backend runs them;
//! production turns it on only for MySQL and MariaDB.
use super::continuation_v2_tests::{GroupCommitGate, SeededTurn, fixture_polling};
use super::{RuntimeError, continuation_v2, store::Store};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::task::JoinHandle;

/// A fault the leader injects into the member whose task this names.
pub(super) enum GroupFault {
    /// A database error after the member's work was released.
    Database(String),
    /// The member reaches a transition of its own.
    Boundary(String),
}

impl GroupFault {
    pub(super) fn task_id(&self) -> &str {
        match self {
            Self::Database(task_id) | Self::Boundary(task_id) => task_id,
        }
    }
}

/// One turn a fixture queues.
#[derive(Clone)]
enum Fixture {
    WorkflowTask { task_id: String, run_id: String, body: Value },
    Activity { task_id: String, body: Value },
    V2(SeededTurn),
}

impl Fixture {
    fn task_id(&self) -> &str {
        match self {
            Self::WorkflowTask { task_id, .. } | Self::Activity { task_id, .. } => task_id,
            Self::V2(seed) => &seed.task_id,
        }
    }

    fn with_owner(mut self, owner: &str) -> Self {
        match &mut self {
            Self::WorkflowTask { body, .. } | Self::Activity { body, .. } => body["lease_owner"] = json!(owner),
            Self::V2(seed) => seed.body["lease_owner"] = json!(owner),
        }
        self
    }
}

fn is_unavailable(outcome: &super::Result<Value>) -> bool {
    matches!(outcome, Err(RuntimeError::Refused { reason: "storage_unavailable", .. }))
}

fn recorded(fixture: &Fixture, outcome: &super::Result<Value>) -> bool {
    let answer = outcome.as_ref().unwrap_or_else(|error| panic!("{} failed: {error:?}", fixture.task_id()));
    match fixture {
        Fixture::V2(_) => {
            assert_eq!(answer["continuation"]["outcome"], "accepted", "{answer}");
            answer["recorded"] == true
        }
        Fixture::WorkflowTask { .. } | Fixture::Activity { .. } => answer["recorded"] == true,
    }
}

store_methods! {
    /// This store with group commit on, whatever its backend.
    fn grouped(&self) -> Self {
        let mut store = self.in_namespace(&self.namespace);
        store.grouped_transitions = Some(Arc::default());
        store
    }

    async fn run_fixture(&self, fixture: Fixture) -> super::Result<Value> {
        let codec = Arc::new(tokio::sync::Semaphore::new(1));
        match fixture {
            Fixture::WorkflowTask { task_id, body, .. } => self.complete_or_checkpoint(&task_id, body, codec, Default::default(),
                None, fixture_polling(), Default::default(), None, None).await,
            Fixture::Activity { task_id, body } => self.complete_activity(&task_id, body, None, fixture_polling()).await,
            Fixture::V2(seed) => {
                let request = continuation_v2::parse(seed.body.get("continuation")).unwrap();
                let result = super::envelope(&seed.body, "result").unwrap();
                self.complete_activity_continuation_v2(&seed.task_id, seed.body, request, None, result, seed.command,
                    Default::default(), codec, None, fixture_polling(), Default::default()).await
            }
        }
    }

    /// A leased workflow task of a new workflow: with `local`, a completion
    /// that records a local activity and completes the workflow (one
    /// five-local-steps turn); otherwise one that schedules an activity.
    async fn seed_workflow_task(&self, name: &str, local: bool) -> Fixture {
        use crate::codec::{Value as Payload, ValueCodec};
        let codec = ValueCodec::new().unwrap();
        let empty = json!({"codec":"avro","blob":codec.encode(&Payload::Array(vec![])).unwrap()});
        self.register(json!({"worker_id":name, "task_queue":name, "runtime":"php",
            "supported_workflow_types":["grouped"], "supported_activity_types":["activity"], "capabilities":["local_activities"],
            "capability_manifest":{"local_activities":{"supported":true}}}),
            &super::QueryTaskConfig::default(), Some("1.20")).await.unwrap();
        self.start(json!({"workflow_id":name, "workflow_type":"grouped", "task_queue":name, "input":empty}),
            BTreeMap::new(), None, None).await.unwrap();
        let task = self.poll(json!({"worker_id":name,"task_queue":name,"timeout_seconds":0}), "workflow", "1.20")
            .await.unwrap()["task"].clone();
        let commands = if local {
            json!([{"type":"record_local_activity", "activity_type":"local.step", "arguments":empty, "result":empty,
                "outcome":"completed", "attempts":[{"attempt_number":1,"outcome":"completed","duration_ms":1}]},
                {"type":"complete_workflow","result":empty}])
        } else {
            json!([{"type":"schedule_activity","activity_type":"activity","arguments":empty}])
        };
        Fixture::WorkflowTask { task_id: task["task_id"].as_str().unwrap().to_owned(),
            run_id: task["run_id"].as_str().unwrap().to_owned(),
            body: json!({"lease_owner":name, "workflow_task_attempt":task["workflow_task_attempt"], "commands":commands}) }
    }

    /// A leased activity of a new workflow, completed without a continuation.
    async fn seed_activity(&self, name: &str) -> Fixture {
        let seed = self.seed_v2_turn(name, 0).await;
        let body = json!({"lease_owner":seed.body["lease_owner"], "activity_attempt_id":seed.body["activity_attempt_id"],
            "result":seed.body["result"]});
        Fixture::Activity { task_id: seed.task_id, body }
    }

    async fn completions(&self, task_id: &str) -> i64 {
        let row = Self::query("SELECT COUNT(*) AS n FROM dw_task_completions WHERE task_id=$1")
            .bind(task_id).fetch_one(&self.pool).await.unwrap();
        DB::number(&row, "n").unwrap()
    }

    async fn last_sequence(&self, run_id: &str) -> i64 {
        let row = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1")
            .bind(run_id).fetch_one(&self.pool).await.unwrap();
        DB::number(&row, "last_history_sequence").unwrap()
    }

    /// Queue `fixtures` in order behind a held writer turn, so the first
    /// leads and the rest join it as the queue allows. The caller releases
    /// the holder.
    async fn queue_fixtures(&self, fixtures: &[Fixture]) -> (super::store::TransitionPermit, Vec<JoinHandle<super::Result<Value>>>) {
        let queue = self.grouped_transitions.clone().unwrap().queue.clone();
        let holder = self.queue_transition().await.unwrap();
        let mut tasks = Vec::new();
        for fixture in fixtures {
            let pending = queue.pending();
            let store = self.in_namespace(&self.namespace);
            let fixture = fixture.clone();
            tasks.push(tokio::spawn(async move { store.run_fixture(fixture).await }));
            // Admit them in a known FIFO order without any linger in the
            // shipped queue.
            tokio::time::timeout(Duration::from_secs(5), async {
                while queue.pending() <= pending {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }).await.unwrap();
        }
        (holder, tasks)
    }

    /// Every joinable kind in one group: a five-local-steps turn (a local
    /// activity marker), a plain activity completion and a v2 continuation,
    /// then an exact repeat of the first, which must see its receipt and
    /// replay. Replies, history wakes and visibility all wait for `COMMIT`,
    /// and each run is woken with its newest sequence. Aborted, only a
    /// member that wrote nothing and ran before any write keeps its answer.
    pub(super) async fn qualify_group_commit_kinds(&self) {
        let store = self.grouped();
        let group = store.grouped_transitions.clone().unwrap();
        for abort in [false, true] {
            let local = store.seed_workflow_task(&format!("gc-local-{abort}"), true).await;
            let activity = store.seed_activity(&format!("gc-activity-{abort}")).await;
            let v2 = store.seed_v2_turn(&format!("gc-v2-{abort}"), 0).await;
            let v2_run = v2.run_id.clone();
            let Fixture::WorkflowTask { run_id: local_run, .. } = &local else { unreachable!() };
            let local_run = local_run.clone();
            let fixtures = if abort {
                // The independent refusal leads: it ran before any write.
                let refused = store.seed_activity(&format!("gc-refused-{abort}")).await.with_owner("another-owner");
                vec![refused, local, activity, Fixture::V2(v2)]
            } else {
                vec![local.clone(), activity, Fixture::V2(v2), local]
            };
            // Seeding commits alone too; count from here.
            let before = group.counts(&store.namespace);
            let local_wait = store.history_wakes.subscribe(&local_run);
            let v2_wait = store.history_wakes.subscribe(&v2_run);
            let gate = Arc::new(super::commit_handoff_tests::CommitGate::default());
            *store.test_group_commit_gate.lock().unwrap() = Some(GroupCommitGate { controls: gate.clone(), abort });
            let (holder, tasks) = store.queue_fixtures(&fixtures).await;
            drop(holder);
            tokio::time::timeout(Duration::from_secs(10), gate.entered.notified()).await.unwrap();
            for (task, fixture) in tasks.iter().zip(&fixtures) {
                assert!(!task.is_finished(), "{}: replies wait for the group's COMMIT", fixture.task_id());
                assert_eq!(store.completions(fixture.task_id()).await, 0, "{}: nothing is visible before COMMIT", fixture.task_id());
            }
            assert_eq!(local_wait.state().committed, None, "no wake before COMMIT");
            assert_eq!(v2_wait.state().commits, 0, "no wake before COMMIT");
            gate.resume.notify_one();
            let mut outcomes = Vec::new();
            for task in tasks {
                outcomes.push(tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap());
            }
            let after = group.counts(&store.namespace);
            assert_eq!(after.groups_rolled_back, before.groups_rolled_back);
            assert_eq!(after.members_retried_alone, before.members_retried_alone);
            if abort {
                assert!(outcomes[0].is_err() && !is_unavailable(&outcomes[0]), "the independent refusal stands: {:?}", outcomes[0]);
                for (fixture, outcome) in fixtures.iter().zip(&outcomes).skip(1) {
                    assert!(is_unavailable(outcome), "{}: {outcome:?}", fixture.task_id());
                    assert_eq!(store.completions(fixture.task_id()).await, 0);
                }
                assert_eq!(after.commits_by_members, before.commits_by_members);
                assert_eq!(local_wait.state().committed, None, "an aborted group wakes nobody");
                drop((local_wait, v2_wait));
                // Nothing was durable: each turn now records alone.
                for fixture in fixtures.into_iter().skip(1) {
                    let outcome = store.run_fixture(fixture.clone()).await;
                    assert!(recorded(&fixture, &outcome), "{}: {outcome:?}", fixture.task_id());
                    assert_eq!(store.completions(fixture.task_id()).await, 1);
                }
            } else {
                for (index, (fixture, outcome)) in fixtures.iter().zip(&outcomes).enumerate() {
                    assert_eq!(recorded(fixture, outcome), index != 3, "{}: {outcome:?}", fixture.task_id());
                    assert_eq!(store.completions(fixture.task_id()).await, 1, "{}", fixture.task_id());
                }
                assert_eq!(outcomes[3].as_ref().unwrap()["reason"], "already_completed");
                // Three members wrote; the replay kept nothing.
                let mut expected = before.commits_by_members;
                expected[2] += 1;
                assert_eq!(after.commits_by_members, expected);
                assert_eq!(local_wait.state().committed, Some(store.last_sequence(&local_run).await));
                assert_eq!(v2_wait.state().committed, Some(store.last_sequence(&v2_run).await));
                let status = Self::query("SELECT status FROM workflow_runs WHERE id=$1").bind(&local_run)
                    .fetch_one(&store.pool).await.unwrap();
                assert_eq!(DB::string(&status, "status").unwrap(), "completed", "the local turn completed its workflow");
            }
        }
    }

    /// Two members race for one workflow task with different commands: the
    /// second is fenced by the first's completion in the same transaction,
    /// as it would be in series, and the first's work stands. Members that
    /// hold another owner's lease or a stale attempt are refused alone.
    pub(super) async fn qualify_group_commit_fencing(&self) {
        let store = self.grouped();
        let first = store.seed_workflow_task("gc-fence", false).await;
        let Fixture::WorkflowTask { task_id, run_id, body } = first.clone() else { unreachable!() };
        let mut conflicting = body.clone();
        conflicting["commands"] = json!([{"type":"complete_workflow","result":body["commands"][0]["arguments"]}]);
        let second = Fixture::WorkflowTask { task_id: task_id.clone(), run_id: run_id.clone(), body: conflicting };
        // Each member's own lease is checked in the group's transaction: a
        // completion by another owner, and one for a stale attempt.
        let foreign = store.seed_workflow_task("gc-fence-owner", true).await.with_owner("another-owner");
        let Fixture::WorkflowTask { task_id: stale_id, run_id: stale_run, mut body } =
            store.seed_workflow_task("gc-fence-attempt", true).await else { unreachable!() };
        body["workflow_task_attempt"] = json!(body["workflow_task_attempt"].as_i64().unwrap() + 1);
        let stale = Fixture::WorkflowTask { task_id: stale_id, run_id: stale_run, body };
        let fixtures = [first.clone(), second, foreign, stale];
        let group = store.grouped_transitions.clone().unwrap();
        let before = group.counts(&store.namespace);
        let (holder, tasks) = store.queue_fixtures(&fixtures).await;
        drop(holder);
        let mut outcomes = Vec::new();
        for task in tasks {
            outcomes.push(tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap());
        }
        assert!(recorded(&first, &outcomes[0]), "{:?}", outcomes[0]);
        assert_eq!(store.completions(&task_id).await, 1);
        for (fixture, outcome) in fixtures.iter().zip(&outcomes).skip(1) {
            assert!(outcome.is_err() && !is_unavailable(outcome), "{} is fenced: {outcome:?}", fixture.task_id());
            let Fixture::WorkflowTask { run_id, .. } = fixture else { unreachable!() };
            let status = Self::query("SELECT status FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&store.pool).await.unwrap();
            assert_ne!(DB::string(&status, "status").unwrap(), "completed", "{}: the fenced completion wrote nothing", fixture.task_id());
        }
        for fixture in &fixtures[2..] {
            assert_eq!(store.completions(fixture.task_id()).await, 0, "{}", fixture.task_id());
        }
        // Each refusal came from the member's own check, not a lost group's
        // retry: one group committed the one member that wrote.
        let after = group.counts(&store.namespace);
        assert_eq!((after.groups_rolled_back, after.members_retried_alone), (before.groups_rolled_back, before.members_retried_alone));
        let mut expected = before.commits_by_members;
        expected[0] += 1;
        assert_eq!(after.commits_by_members, expected);
    }

    /// A database fault in the second member, after its work was released,
    /// loses the group before `COMMIT`. Every member is then retried alone,
    /// once, and each records exactly once.
    pub(super) async fn qualify_group_commit_lost_group(&self) {
        let store = self.grouped();
        let group = store.grouped_transitions.clone().unwrap();
        let fixtures = vec![
            Fixture::V2(store.seed_v2_turn("gc-lost-0", 0).await),
            store.seed_workflow_task("gc-lost-1", true).await,
            store.seed_activity("gc-lost-2").await,
            Fixture::V2(store.seed_v2_turn("gc-lost-3", 0).await),
        ];
        *store.test_group_fault.lock().unwrap() = Some(GroupFault::Database(fixtures[1].task_id().to_owned()));
        let before = group.counts(&store.namespace);
        let (holder, tasks) = store.queue_fixtures(&fixtures).await;
        drop(holder);
        for (task, fixture) in tasks.into_iter().zip(&fixtures) {
            let outcome = tokio::time::timeout(Duration::from_secs(20), task).await.unwrap().unwrap();
            assert!(recorded(fixture, &outcome), "{}: {outcome:?}", fixture.task_id());
            assert_eq!(store.completions(fixture.task_id()).await, 1, "{}", fixture.task_id());
        }
        let after = group.counts(&store.namespace);
        assert_eq!(after.groups_rolled_back, before.groups_rolled_back + 1);
        assert_eq!(after.members_retried_alone, before.members_retried_alone + 4);
        let mut expected = before.commits_by_members;
        expected[0] += 4;
        assert_eq!(after.commits_by_members, expected, "every member committed alone");
    }

    /// A member that reaches a transition of its own is rolled back to its
    /// savepoint and retried alone directly behind its group, ahead of an
    /// exclusive writer that queued after the group.
    pub(super) async fn qualify_group_commit_boundary(&self) {
        let store = self.grouped();
        let group = store.grouped_transitions.clone().unwrap();
        let fixtures = vec![
            store.seed_workflow_task("gc-boundary-0", false).await,
            Fixture::V2(store.seed_v2_turn("gc-boundary-1", 0).await),
            store.seed_activity("gc-boundary-2").await,
        ];
        let retried = fixtures[1].task_id().to_owned();
        *store.test_group_fault.lock().unwrap() = Some(GroupFault::Boundary(retried.clone()));
        let before = group.counts(&store.namespace);
        let (holder, tasks) = store.queue_fixtures(&fixtures).await;
        let queue = group.queue.clone();
        let pending = queue.pending();
        let writer = {
            let store = store.in_namespace(&store.namespace);
            let retried = retried.clone();
            // It reads under the writer lock: the commit handoff hands the
            // queue on before the retry's COMMIT returns, and the database
            // lock orders the writer after it.
            tokio::spawn(async move {
                let mut tx = store.begin().await.unwrap();
                let row = Self::query("SELECT COUNT(*) AS n FROM dw_task_completions WHERE task_id=$1")
                    .bind(&retried).fetch_one(&mut *tx).await.unwrap();
                tx.rollback().await.unwrap();
                DB::number(&row, "n").unwrap()
            })
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while queue.pending() <= pending {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }).await.unwrap();
        drop(holder);
        for (task, fixture) in tasks.into_iter().zip(&fixtures) {
            let outcome = tokio::time::timeout(Duration::from_secs(20), task).await.unwrap().unwrap();
            assert!(recorded(fixture, &outcome), "{}: {outcome:?}", fixture.task_id());
            assert_eq!(store.completions(fixture.task_id()).await, 1, "{}", fixture.task_id());
        }
        assert_eq!(tokio::time::timeout(Duration::from_secs(20), writer).await.unwrap().unwrap(), 1,
            "the retried member ran before the writer queued behind its group");
        let after = group.counts(&store.namespace);
        assert_eq!(after.members_retried_alone, before.members_retried_alone + 1);
        assert_eq!(after.groups_rolled_back, before.groups_rolled_back);
        let mut expected = before.commits_by_members;
        expected[0] += 1;
        expected[1] += 1;
        assert_eq!(after.commits_by_members, expected, "a group of two, then the retry alone");
    }

    pub(super) async fn qualify_group_commit(&self) {
        self.qualify_group_commit_kinds().await;
        self.qualify_group_commit_fencing().await;
        self.qualify_group_commit_lost_group().await;
        self.qualify_group_commit_boundary().await;
    }
}

#[tokio::test]
async fn sqlite_group_commit_qualifies() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("group-commit.sqlite");
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(file.to_str().unwrap()).await.unwrap());
    store.qualify_group_commit().await;
    store.close().await;
}

#[test]
fn the_switch_is_read_from_its_documented_name() {
    let source = include_str!("group_commit.rs");
    assert!(source.contains(r#"std::env::var("DW_MYSQL_GROUP_COMMIT")"#), "the paired harness looks for this read");
    assert!(crate::config_audit::NATIVE_HONORED.iter().any(|setting| setting.name == "DW_MYSQL_GROUP_COMMIT"));
}
