//! Server #1181: the v2 accept path's statements do not depend on the
//! run's history length, and it reads no history page.
use super::{continuation_v2, store::Store};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

/// Server #1683: the full run reads a v2 step still makes with the run
/// snapshot on. Where the backend patches rows, the step reads its run once:
/// its history, status and sticky writes are patched into the cached row.
/// Elsewhere it reads the run again after each made the row stale.
/// With `DW_ASYNC_RUN_SUMMARY` the commit's projection, the last reread,
/// moves to the projector.
const fn run_rows<DB: super::backend::Backend>(deferred: bool) -> usize {
    if DB::PATCHES_ROWS { 1 } else if deferred { 3 } else { 4 }
}
/// And its registration reads, incarnation token included.
const REGISTRATIONS: usize = 1;

pub(super) struct GroupCommitGate {
    pub(super) controls: Arc<super::commit_handoff_tests::CommitGate>,
    pub(super) abort: bool,
}

#[derive(Clone)]
pub(super) struct SeededTurn {
    pub(super) task_id: String,
    pub(super) run_id: String,
    pub(super) body: Value,
    pub(super) command: Value,
}

pub(super) fn fixture_polling() -> super::carried_polls::Config<'static> {
    super::carried_polls::Config { protocol: Some("1.20"), pages: Default::default(), default_wait: 30 }
}

store_methods! {
    /// One v2 step after `prior` side-effect events, measured. The worker
    /// and its queue are named after the workflow, so each step's carried
    /// activity lease is its own.
    pub(super) async fn seed_v2_turn(&self, workflow: &str, prior: usize) -> SeededTurn {
        use crate::codec::{Value as Payload, ValueCodec};
        let entry = json!({"supported":true,"minimum_protocol_version":"1.18"});
        self.register(json!({"worker_id":workflow,"task_queue":workflow,"runtime":"php","build_id":"build-1",
            "supported_workflow_types":["echo"],"supported_activity_types":["activity"],
            "capabilities":["sticky_execution","sticky_history_suffix"],
            "capability_manifest":{"local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
                "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},"sticky_execution":entry,
                "sticky_history_suffix":{"supported":true,"minimum_protocol_version":"1.18","version":1}}}),
            &super::QueryTaskConfig::default(), Some("1.20")).await.unwrap();
        let codec = ValueCodec::new().unwrap();
        let empty = json!({"codec":"avro","blob":codec.encode(&Payload::Array(vec![])).unwrap()});
        let polling = fixture_polling();
        self.start(json!({"workflow_id":workflow,"workflow_type":"echo","task_queue":workflow,"input":empty}),
            BTreeMap::new(), None, None).await.unwrap();
        let task = self.poll(json!({"worker_id":workflow,"task_queue":workflow,"timeout_seconds":0}), "workflow", "1.20")
            .await.unwrap()["task"].clone();
        assert_eq!(task["workflow_id"], workflow);
        let mut commands: Vec<Value> = (0..prior).map(|_| json!({"type":"record_side_effect","result":empty})).collect();
        commands.push(json!({"type":"schedule_activity","activity_type":"activity","arguments":empty}));
        let sticky = |task: &Value, through: &Value| json!({"worker_id":workflow,"workflow_id":task["workflow_id"],
            "run_id":task["run_id"],"build_id":"build-1","ttl_seconds":300,"history_last_sequence":through});
        let seeded = self.complete_or_checkpoint(task["task_id"].as_str().unwrap(), json!({"lease_owner":workflow,
            "workflow_task_attempt":task["workflow_task_attempt"],"commands":commands,
            "sticky_cache":sticky(&task, &task["history_last_sequence"]),"continuation_tail":{"version":2},
            "activity_poll":{"worker_id":workflow,"task_queue":workflow,"poll_request_id":format!("{workflow}-seed"),"timeout_seconds":0}}),
            Arc::new(tokio::sync::Semaphore::new(1)), Default::default(), None, polling, Default::default(), None, None).await.unwrap();
        let activity = seeded["activity_poll"]["answer"]["task"].clone();
        // A long seed's tail is over its budget; the worker's cache is the
        // run's whole history either way.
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
        let mut command_body = json!({"lease_owner":workflow,"workflow_task_attempt":1,"commands":request.commands,
            "sticky_cache":request.sticky_cache,"continuation_tail":{"version":2}});
        command_body["activity_poll"] = body["activity_poll"].clone();
        SeededTurn { task_id: activity["task_id"].as_str().unwrap().to_owned(), run_id: activity["run_id"].as_str().unwrap().to_owned(),
            body, command: command_body }
    }

    async fn measured_v2_step(&self, workflow: &str, prior: usize) -> (Value, super::sql_counts::Counts) {
        let seed = self.seed_v2_turn(workflow, prior).await;
        let request = continuation_v2::parse(seed.body.get("continuation")).unwrap();
        let result = super::envelope(&seed.body, "result").unwrap();
        let (answer, counts) = super::sql_counts::measure(self.complete_activity_continuation_v2(&seed.task_id,
            seed.body, request, None, result, seed.command, Default::default(), Arc::new(tokio::sync::Semaphore::new(1)), None,
            fixture_polling(), Default::default())).await;
        let answer = answer.unwrap();
        assert_eq!(answer["continuation"]["outcome"], "accepted", "{answer}");
        assert_eq!(answer["activity_poll"]["leased"], true, "{answer}");
        (answer, counts)
    }

    pub(super) async fn qualify_v2_staged_group(&self) {
        let polling = fixture_polling();
        let codec = Arc::new(tokio::sync::Semaphore::new(1));
        for interrupt in [false, true] {
            let mut jobs = Vec::new();
            for index in 0..3 {
                let fixture = self.seed_v2_turn(&format!("staged-{interrupt}-{index}"), 0).await;
                let mut supplied = fixture.body.clone();
                if index == 1 {
                    supplied["lease_owner"] = json!("different-fixture-owner");
                }
                let preflight = self.v2_preflight(supplied, polling).await.unwrap();
                jobs.push((fixture, preflight));
            }
            let mut group = self.begin().await.unwrap();
            let mut fixtures = Vec::new();
            for (index, (fixture, preflight)) in jobs.into_iter().enumerate() {
                let request = continuation_v2::parse(fixture.body.get("continuation")).unwrap();
                let result = super::envelope(&fixture.body, "result").unwrap();
                let member = group.begin_group_member(Arc::default()).await.unwrap();
                let outcome = self.stage_v2_turn(member, fixture.task_id.clone(), preflight, request, None, result,
                    fixture.command.clone(), Default::default(), codec.clone(), None, polling, Default::default(), None).await;
                if index == 1 {
                    assert!(matches!(outcome, Err(super::RuntimeError::Refused { reason: "lease_owner_mismatch", .. })));
                } else {
                    let (member, staged) = outcome.unwrap();
                    let continuation_v2::StagedAnswer::Recorded(answer) = staged else { panic!("expected fresh write") };
                    assert_eq!(answer["continuation"]["outcome"], "accepted", "{answer}");
                    member.commit().await.unwrap();
                }
                fixtures.push(fixture);
            }
            for fixture in &fixtures {
                assert_eq!(self.staged_v2_receipt_count(&fixture.task_id).await, 0);
            }
            if interrupt {
                drop(group);
            } else {
                group.commit().await.unwrap();
            }
            for (index, fixture) in fixtures.into_iter().enumerate() {
                assert_eq!(self.staged_v2_receipt_count(&fixture.task_id).await, i64::from(!interrupt && index != 1));
                if index == 1 { continue; }
                let request = continuation_v2::parse(fixture.body.get("continuation")).unwrap();
                let result = super::envelope(&fixture.body, "result").unwrap();
                let retried = self.complete_activity_continuation_v2(&fixture.task_id, fixture.body, request, None, result,
                    fixture.command, Default::default(), codec.clone(), None, polling, Default::default()).await.unwrap();
                assert_eq!(retried["continuation"]["outcome"], "accepted", "{retried}");
                assert_eq!(retried["recorded"], interrupt, "{retried}");
            }
        }
    }

    pub(super) async fn qualify_v2_grouped_admission(&self) {
        let mut store = self.in_namespace(&self.namespace);
        let group = Arc::new(super::group_commit::GroupCommit::default());
        store.grouped_transitions = Some(group.clone());
        let queue = group.queue.clone();
        for abort in [false, true] {
            let mut fixtures = Vec::new();
            for index in 0..3 {
                fixtures.push(store.seed_v2_turn(&format!("fifo-{abort}-{index}"), 0).await);
            }
            // An exact retry must see the first member's receipt only after
            // that member has run. It cannot record another continuation.
            let retry_index = fixtures.len();
            fixtures.push(fixtures[0].clone());
            let ids: Vec<_> = fixtures.iter().map(|fixture| fixture.task_id.clone()).collect();
            let holder = store.queue_transition().await.unwrap();
            let gate = Arc::new(super::commit_handoff_tests::CommitGate::default());
            *store.test_group_commit_gate.lock().unwrap() = Some(GroupCommitGate { controls: gate.clone(), abort });
            let mut tasks = Vec::new();
            for (index, fixture) in fixtures.into_iter().enumerate() {
                let scoped = store.in_namespace(&store.namespace);
                tasks.push(tokio::spawn(async move {
                    let request = continuation_v2::parse(fixture.body.get("continuation")).unwrap();
                    let result = super::envelope(&fixture.body, "result").unwrap();
                    let mut body = fixture.body;
                    if index == 1 {
                        body["lease_owner"] = json!("different-fixture-owner");
                    }
                    scoped.complete_activity_continuation_v2(&fixture.task_id, body, request, None, result,
                        fixture.command, Default::default(), Arc::new(tokio::sync::Semaphore::new(1)), None,
                        fixture_polling(), Default::default()).await
                }));
                // Admit the retries in a known FIFO order without any sleep
                // or added linger in the shipped queue.
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while queue.pending() < index + 2 {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                }).await.unwrap();
            }
            drop(holder);
            tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified()).await.unwrap();
            for (task, id) in tasks.iter().zip(&ids) {
                assert!(!task.is_finished(), "all replies wait for the shared commit");
                assert_eq!(store.staged_v2_receipt_count(id).await, 0);
            }
            gate.resume.notify_one();
            let mut first = None;
            for (index, (task, id)) in tasks.into_iter().zip(ids).enumerate() {
                let outcome = task.await.unwrap();
                if abort {
                    assert!(matches!(outcome, Err(super::RuntimeError::Refused { reason: "storage_unavailable", .. })));
                } else if index == 1 {
                    assert!(matches!(outcome, Err(super::RuntimeError::Refused { reason: "lease_owner_mismatch", .. })));
                } else {
                    let answer = outcome.unwrap();
                    assert_eq!(answer["continuation"]["outcome"], "accepted", "{answer}");
                    assert_eq!(answer["recorded"], index != retry_index, "{answer}");
                    let next = answer["activity_poll"]["answer"]["task"]["task_id"].as_str().unwrap();
                    if index == 0 {
                        first = Some((answer["continuation"].clone(), next.to_owned()));
                    } else if index == retry_index {
                        let (continuation, task_id) = first.as_ref().unwrap();
                        assert_eq!(&answer["continuation"], continuation);
                        assert_eq!(next, task_id);
                    }
                }
                assert_eq!(store.staged_v2_receipt_count(&id).await, i64::from(!abort && index != 1));
            }
            // The seeding completions committed alone; one group of two wrote.
            assert_eq!(group.counts(&store.namespace).commits_by_members[1..], [1, 0, 0]);
            assert_eq!(group.counts("another-namespace").commits_by_members, [0; 4]);
        }
    }

    async fn staged_v2_receipt_count(&self, task_id: &str) -> i64 {
        let row = Self::query("SELECT COUNT(*) AS n FROM dw_task_completions WHERE task_id=$1")
            .bind(task_id).fetch_one(&self.pool).await.unwrap();
        DB::number(&row, "n").unwrap()
    }

    pub(super) async fn qualify_v2_statement_counts(&self) {
        // Both histories hold a side effect, so both read the latest
        // authored wait event (Server #1683 skips it for a run with none).
        let (_, short) = self.measured_v2_step("v2-counts-short", 1).await;
        let (_, long) = self.measured_v2_step("v2-counts-long", 300).await;
        // Shared maintenance outside the v2 path: every transition's commit
        // projects the run summary from its history in 16-event pages (from
        // the cached fold's checked prefix once the run is long), a
        // wait-position pass moves waits that opened in the same millisecond,
        // and two sweeps throttled to one per interval drop expired poll
        // answers and poll receipts, whenever a slow step crosses an interval.
        let shared = [DB::SUMMARY_HISTORY_SQL, super::terminal_summary::FOLD_PREFIX_SQL, DB::WAIT_POSITION_MOVES, DB::WORKFLOW_POLL_EXPIRED, DB::POLL_RECEIPT_CLEANUP_SQL,
            "UPDATE workflow_run_waits SET position=$1 WHERE id=$2 AND workflow_run_id=$3"];
        let entries = |counts: &super::sql_counts::Counts| counts.entries().into_iter()
            .filter(|(sql, _)| !shared.contains(sql))
            .map(|(sql, count)| format!("{count} {}", &sql[..sql.len().min(160)])).collect::<Vec<_>>();
        for counts in [&short, &long] {
            assert_eq!(counts.count(DB::HISTORY_PAGE), 0, "the resumed task's claim presents no history: {:#?}", entries(counts));
            assert_eq!(counts.count("SELECT event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 ORDER BY sequence"), 0,
                "the nested meter charges the remembered result");
            assert_eq!(counts.count("SELECT status,last_heartbeat_at FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2"), 0,
                "the nested guard reuses the carried claim's fenced owner");
            assert_eq!(counts.count_prefix("SELECT t.*,c.receipt FROM workflow_tasks t LEFT JOIN dw_task_completions"), 2,
                "one task read for the activity and one for its resumed workflow task: {:#?}", entries(counts));
            assert_eq!(counts.count(continuation_v2::CONTINUATION_PROOF_SQL), 1);
            assert_eq!(counts.count("SELECT id FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence=$2"), 0,
                "the indexed boundary ID is read with the pending work");
            assert_eq!(counts.count(DB::QUERY_CACHE_PUT_PAIR), 1,
                "the carried workflow claim stores its answer once: {:#?}", entries(counts));
            assert_eq!(counts.count("INSERT INTO dw_task_completions(task_id,receipt) VALUES ($1,$2)"), 2);
            // Server #1683: the claim's census returns the start payload, one
            // census answers the completion's follow-up reads, and the
            // authored-sequence statement skips the scope read of a run
            // with no scope event.
            assert_eq!(counts.count(super::run_describe::STARTED_PAYLOAD_SQL), 0, "{:#?}", entries(counts));
            assert_eq!(counts.count(super::follow_up_census::FOLLOW_UP_CENSUS_SQL), 1, "{:#?}", entries(counts));
            for read in [super::follow_up_census::SCOPE_REQUESTS_SQL, super::follow_up_census::STOP_RECEIPTS_SQL,
                super::follow_up_census::NEXT_UPDATE_SQL, super::follow_up_census::RECEIVED_SIGNALS_SQL, super::store::AUTHORED_SCOPES_SQL] {
                assert_eq!(counts.count(read), 0, "{read}: {:#?}", entries(counts));
            }
            assert_eq!(counts.count_prefix("UPDATE dw_task_completions SET receipt="), 0);
            // Server #1683: MySQL and MariaDB keep the savepoints of kept work
            // instead of releasing each one.
            let releases = |savepoints: usize| if DB::RELEASES_SAVEPOINTS { savepoints } else { 0 };
            assert_eq!(counts.count("SAVEPOINT dw_activity_continuation"), 1);
            assert_eq!(counts.count("RELEASE SAVEPOINT dw_activity_continuation"), releases(1));
            let claims = counts.count("SAVEPOINT dw_poll_claim");
            assert!(claims >= 1, "the carried claims: {:#?}", entries(counts));
            assert_eq!(counts.count("RELEASE SAVEPOINT dw_poll_claim"), releases(claims));
            assert_eq!(counts.count_prefix("ROLLBACK TO SAVEPOINT"), 0);
            Self::assert_carriers_admitted_before_lock(counts);
        }
        for counts in [&short, &long] {
            Self::assert_run_snapshot_reads(counts, false);
        }
        let (short, long) = (entries(&short), entries(&long));
        let differing: Vec<_> = short.iter().filter(|entry| !long.contains(entry))
            .chain(long.iter().filter(|entry| !short.contains(entry))).collect();
        assert!(differing.is_empty(), "the same statements whatever the history length: {differing:#?}");
    }

    /// Server #1683: a step admits both of its carried polls, the activity
    /// result's workflow poll and the nested completion's activity poll,
    /// before it takes the writer lock. It holds the lock across no pool read:
    /// each admission's draining refusal and fence snapshot are read first.
    pub(super) fn assert_carriers_admitted_before_lock(counts: &super::sql_counts::Counts) {
        const DRAINING: &str = "SELECT task_queue,build_id,status FROM workflow_worker_registrations WHERE worker_id=$1 AND namespace=$2";
        let fence = super::worker_poll_fence::FENCE_ROW;
        assert_eq!(counts.locked(continuation_v2::CONTINUATION_PROOF_SQL), 1, "the proof runs under the writer lock");
        assert_eq!(counts.count(DRAINING), 2, "one draining refusal per carried poll");
        assert_eq!(counts.locked(DRAINING), 0, "no carried poll is admitted under the writer lock");
        // With the run snapshot off, the claims' fence checks read the same
        // row inside the transaction.
        assert_eq!(counts.count(fence) - counts.locked(fence), 2, "one fence snapshot per carried poll, before the lock");
        if super::run_snapshot::configured() {
            assert_eq!(counts.locked(fence), 0, "the claims' fence checks use the transaction's registration");
        }
    }

    /// Server #1683: with the run snapshot on, the step reads each run row,
    /// registration and activation probe it already read only after a write
    /// dropped them. `replay`: the store reads SDK behavior flags.
    pub(super) fn assert_run_snapshot_reads(counts: &super::sql_counts::Counts, replay: bool) {
        let all = counts.entries().into_iter().map(|(sql, count)| format!("{count} {}", &sql[..sql.len().min(120)])).collect::<Vec<_>>();
        if !super::run_snapshot::configured() {
            return;
        }
        // Answered by a cached row: every narrow run and registration read.
        for narrow in ["SELECT status FROM workflow_runs WHERE id=$1", "SELECT workflow_type,workflow_class FROM workflow_runs WHERE id=$1",
            "SELECT workflow_instance_id FROM workflow_runs WHERE id=$1", "SELECT last_history_sequence FROM workflow_runs WHERE id=$1",
            super::run_snapshot::CURRENT_TOKEN_SQL, "SELECT capabilities FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2",
            "SELECT build_id,sdk_version FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2",
            "SELECT capabilities,capability_manifest,build_id,sdk_version,process_metrics FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2"] {
            assert_eq!(counts.count(narrow), 0, "{narrow}: {all:#?}");
        }
        // With `DW_ASYNC_RUN_SUMMARY` the commit writes an outbox row, and
        // the run row the projection reads moves to the projector.
        let deferred = DB::ASYNC_SUMMARY_BEGIN.is_some() && super::async_run_summary::requested();
        assert_eq!(counts.count(super::run_snapshot::RUN_ROW_SQL), run_rows::<DB>(deferred), "{all:#?}");
        assert_eq!(counts.count(super::async_run_summary::OUTBOX_INSERT), usize::from(deferred), "{all:#?}");
        assert_eq!(counts.count(super::worker_poll_fence::FENCE_REGISTRATION), REGISTRATIONS, "{all:#?}");
        let probes = counts.count_prefix("SELECT 1 FROM dw_sdk_behavior_flag_activations");
        assert_eq!(probes, if replay { 1 } else { 0 }, "{all:#?}");
    }

    /// Every history write updates the remembered sequence, a remembering
    /// transaction keeps the events it wrote, and `rollback_continuation`
    /// rewinds both.
    pub(super) async fn qualify_remembered_history(&self) {
        use crate::codec::{Value as Payload, ValueCodec};
        let empty = json!({"codec":"avro","blob":ValueCodec::new().unwrap().encode(&Payload::Array(vec![])).unwrap()});
        let started = self.start(json!({"workflow_id":"remembered","workflow_type":"echo","task_queue":"remembered","input":empty}),
            BTreeMap::new(), None, None).await.unwrap();
        let run_id = started["run_id"].as_str().unwrap();
        let mut tx = self.begin().await.unwrap();
        let row = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut *tx).await.unwrap();
        let start = DB::number(&row, "last_history_sequence").unwrap();
        assert!(tx.history_sequences.is_empty(), "nothing is remembered before a write");
        Self::append(&mut tx, run_id, "SideEffectRecorded", json!({"result":null}), None, None).await.unwrap();
        assert_eq!(tx.history_sequences.get(run_id), Some(&(start + 1)));
        let saved = tx.continuation_savepoint().await.unwrap();
        tx.remembered_events = Some(Vec::new());
        Self::append(&mut tx, run_id, "SideEffectRecorded", json!({"result":"remembered"}), None, None).await.unwrap();
        // A batch allocation, as local activities write, is remembered too.
        Self::allocate_history_sequences(&mut tx, run_id, 2).await.unwrap();
        assert_eq!(tx.history_sequences.get(run_id), Some(&(start + 4)));
        let remembered = tx.remembered_events.as_ref().unwrap();
        assert_eq!(remembered.len(), 1);
        assert_eq!(remembered[0].0, "SideEffectRecorded");
        assert_eq!(remembered[0].1["result"], "remembered");
        tx.rollback_continuation(saved).await.unwrap();
        assert_eq!(tx.history_sequences.get(run_id), Some(&(start + 1)), "the savepoint rewinds the sequence");
        assert!(tx.remembered_events.is_none(), "and the remembered events");
        let row = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(DB::number(&row, "last_history_sequence").unwrap(), start + 1, "matching the database");
        // A rolled-back poll claim rewinds both the same way; a released one
        // keeps its writes.
        tx.remembered_events = Some(Vec::new());
        let claim = tx.poll_savepoint().await.unwrap();
        Self::append(&mut tx, run_id, "SideEffectRecorded", json!({"result":"claimed"}), None, None).await.unwrap();
        assert_eq!(tx.history_sequences.get(run_id), Some(&(start + 2)));
        tx.rollback_poll_claim(claim).await.unwrap();
        assert_eq!(tx.history_sequences.get(run_id), Some(&(start + 1)), "the poll savepoint rewinds the sequence");
        assert_eq!(tx.remembered_events.as_ref().map(Vec::len), Some(0), "and the remembered events");
        let claim = tx.poll_savepoint().await.unwrap();
        Self::append(&mut tx, run_id, "SideEffectRecorded", json!({"result":"kept"}), None, None).await.unwrap();
        tx.release_poll_claim().await.unwrap();
        drop(claim);
        assert_eq!(tx.history_sequences.get(run_id), Some(&(start + 2)));
        assert_eq!(tx.remembered_events.as_ref().map(Vec::len), Some(1));
        let row = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(DB::number(&row, "last_history_sequence").unwrap(), start + 2, "matching the database");
        // Server #1683: MySQL and MariaDB keep released savepoints until the
        // transaction ends. A claim that reuses the name rolls back to its own
        // point, not to the kept one before it.
        let claim = tx.poll_savepoint().await.unwrap();
        Self::append(&mut tx, run_id, "SideEffectRecorded", json!({"result":"refused"}), None, None).await.unwrap();
        tx.rollback_poll_claim(claim).await.unwrap();
        let row = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(DB::number(&row, "last_history_sequence").unwrap(), start + 2, "the reused name rewinds only its own claim");
        // A claim kept inside a continuation that is then rolled back goes
        // with it, and a later claim and continuation work as before.
        let saved = tx.continuation_savepoint().await.unwrap();
        let claim = tx.poll_savepoint().await.unwrap();
        Self::append(&mut tx, run_id, "SideEffectRecorded", json!({"result":"nested"}), None, None).await.unwrap();
        tx.release_poll_claim().await.unwrap();
        drop(claim);
        tx.rollback_continuation(saved).await.unwrap();
        let claim = tx.poll_savepoint().await.unwrap();
        Self::append(&mut tx, run_id, "SideEffectRecorded", json!({"result":"after"}), None, None).await.unwrap();
        tx.rollback_poll_claim(claim).await.unwrap();
        let saved = tx.continuation_savepoint().await.unwrap();
        Self::append(&mut tx, run_id, "SideEffectRecorded", json!({"result":"continued"}), None, None).await.unwrap();
        tx.release_continuation().await.unwrap();
        drop(saved);
        let row = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(DB::number(&row, "last_history_sequence").unwrap(), start + 3, "only the released continuation's event is kept");
        assert_eq!(tx.history_sequences.get(run_id), Some(&(start + 3)));
        tx.commit().await.unwrap();
        let events = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='SideEffectRecorded' ORDER BY sequence")
            .bind(run_id).fetch_all(&self.pool).await.unwrap();
        let results: Vec<String> = events.iter().map(|row| DB::document_row(row, "payload").unwrap()["result"].to_string()).collect();
        assert_eq!(results, ["null", "\"kept\"", "\"continued\""], "the committed history holds exactly the kept writes");
    }
}

#[tokio::test]
async fn sqlite_remembered_history_follows_every_write_and_rewinds() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(directory.path().join("remembered.sqlite").to_str().unwrap()).await.unwrap());
    store.qualify_remembered_history().await;
    store.close().await;
}

#[tokio::test]
async fn sqlite_v2_statements_do_not_depend_on_history_length() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(directory.path().join("v2-counts.sqlite").to_str().unwrap()).await.unwrap());
    store.qualify_v2_statement_counts().await;
    store.close().await;
}

/// Server #1995: a debug build's v2 qualification, its measured steps
/// included, runs in 1.25 MiB of stack, so the test above keeps at least
/// 768 KiB of its test thread's 2 MiB. While `sql_counts::measure` held the
/// measured step inline, that test needed all but a few KiB of the 2 MiB and
/// sometimes overflowed in CI. The stack doesn't depend on the run's history
/// length. A step that outgrows the budget fails here every time.
///
/// The thread runs in a child process, this binary filtered to this test, so
/// an overflow, which aborts the process, fails this test instead of the
/// whole binary.
#[test]
fn sqlite_v2_statement_counts_fit_a_bounded_stack() {
    const CHILD: &str = "DW_V2_STACK_BUDGET_CHILD";
    const STACK: usize = 1280 * 1024;
    let test = "runtime::continuation_v2_tests::sqlite_v2_statement_counts_fit_a_bounded_stack";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture", "--test-threads=1"]).env(CHILD, "1").output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("test result: ok. 1 passed"),
            "the v2 qualification needs more than {STACK} bytes of stack\n{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("v2-stack.sqlite");
    std::thread::Builder::new().name("v2-stack-budget".into()).stack_size(STACK).spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        // Boxed: the qualification's own future is on the heap, as a spawned
        // task's is.
        runtime.block_on(Box::pin(async {
            let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(file.to_str().unwrap()).await.unwrap());
            store.qualify_v2_statement_counts().await;
            store.close().await;
        }));
    }).unwrap().join().unwrap();
}

/// Server #1683: the activation probes of a store that reads SDK behavior
/// flags, as every production store does, are answered once per step.
#[tokio::test]
async fn sqlite_v2_step_probes_activations_once() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::<sqlx::Sqlite>::new(super::sqlite::open(directory.path().join("v2-probes.sqlite").to_str().unwrap()).await.unwrap());
    store.workflow_turn_mode = super::workflow_turns::Mode::Replay;
    let (_, counts) = store.measured_v2_step("v2-probes", 0).await;
    Store::<sqlx::Sqlite>::assert_run_snapshot_reads(&counts, true);
    store.close().await;
}

#[tokio::test]
async fn sqlite_v2_staged_group_retains_refusal_isolation_and_visibility() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("v2-staged-group.sqlite");
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(file.to_str().unwrap()).await.unwrap());
    store.qualify_v2_staged_group().await;
    store.close().await;
}


#[tokio::test]
async fn sqlite_fifo_group_commit_releases_replies_only_after_success() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("v2-fifo-group.sqlite");
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(file.to_str().unwrap()).await.unwrap());
    store.qualify_v2_grouped_admission().await;
    store.close().await;
}
