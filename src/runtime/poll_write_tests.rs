//! Compare stored snapshots/projections and count actual transition SQL.
use super::store::Store;
use serde_json::json;
use std::collections::BTreeMap;

store_methods! {
    pub(super) async fn qualify_activity_completion_without_readback(&self) {
        let codec = crate::codec::ValueCodec::new().unwrap();
        let input = codec.encode(&crate::codec::Value::Array(vec![])).unwrap();
        let result = json!({"codec":"avro","blob":codec.encode(&crate::codec::Value::String("finished — café".into())).unwrap()});
        for legacy in [false, true] {
            let queue = format!("completion-snapshot-{legacy}");
            let worker = format!("snapshot-worker-{legacy}");
            self.register(json!({"worker_id":worker,"task_queue":queue,"runtime":"php",
                "supported_workflow_types":["snapshot"],"supported_activity_types":["snapshot"]}),
                &super::QueryTaskConfig::default(),Some("1.20")).await.unwrap();
            let run = self.start(json!({"workflow_id":queue,"workflow_type":"snapshot","task_queue":queue,
                "input":{"codec":"avro","blob":input}}), BTreeMap::new(), None, None).await.unwrap();
            let run_id = run["run_id"].as_str().unwrap();
            let workflow = self.poll(json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":0}),
                "workflow","1.20").await.unwrap()["task"].clone();
            self.complete_or_checkpoint(workflow["task_id"].as_str().unwrap(),
                json!({"lease_owner":worker,"workflow_task_attempt":workflow["workflow_task_attempt"],
                    "commands":[{"type":"schedule_activity","activity_type":"snapshot",
                        "arguments":{"codec":"avro","blob":input},
                        "retry_policy":{"max_attempts":2,"backoff_seconds":[]},
                        "start_to_close_timeout":120,"schedule_to_close_timeout":600,"heartbeat_timeout":300}]}),
                std::sync::Arc::new(tokio::sync::Semaphore::new(1)), Default::default(), None,
                super::carried_polls::Config {protocol:Some("1.20"),pages:Default::default(),default_wait:30},
                Default::default(), None, None).await.unwrap();
            let activity = Self::query("SELECT id FROM activity_executions WHERE workflow_run_id=$1")
                .bind(run_id).fetch_one(&self.pool).await.unwrap();
            let scheduled_id = DB::string(&activity, "id").unwrap();
            let old_attempt_time = super::store::now() - chrono::Duration::seconds(1);
            Self::query("UPDATE activity_executions SET last_heartbeat_at=$1,close_deadline_at=$2,heartbeat_deadline_at=$3 WHERE id=$4")
                .bind(DB::bind_time(old_attempt_time)).bind(DB::bind_time(old_attempt_time))
                .bind(DB::bind_time(old_attempt_time)).bind(&scheduled_id).execute(&self.pool).await.unwrap();
            let (claim, counts) = super::sql_counts::measure(self.poll(
                json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":0}),
                "activity","1.20")).await;
            let task = claim.unwrap()["task"].clone();
            let activity_id = task["activity_execution_id"].as_str().unwrap();
            assert_eq!(activity_id, scheduled_id);
            assert_eq!(counts.count("SELECT * FROM activity_executions WHERE id=$1"), 0,
                "claim must not reread the execution it just updated");
            let stored = Self::query("SELECT * FROM activity_executions WHERE id=$1")
                .bind(activity_id).fetch_one(&self.pool).await.unwrap();
            let started = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityStarted'")
                .bind(run_id).fetch_one(&self.pool).await.unwrap();
            let mut started = DB::document_row(&started, "payload").unwrap();
            assert_eq!(started["activity_attempt_id"], task["activity_attempt_id"]);
            assert_eq!(started["attempt_number"], task["attempt_number"]);
            assert_eq!(started["task"]["id"], task["task_id"]);
            for field in ["activity_attempt_id", "attempt_number", "task"] {
                started.as_object_mut().unwrap().remove(field);
            }
            assert_eq!(started, Self::activity_payload(&stored).unwrap(),
                "the started event must match the stored-row reference");
            assert_eq!(started["activity"]["status"], "running");
            assert_eq!(started["activity"]["attempt_count"], task["attempt_number"]);
            assert_eq!(started["activity"]["attempt_id"], task["activity_attempt_id"]);
            assert!(started["activity"].get("last_heartbeat_at").is_none());
            let deadlines = super::activity_deadlines::deadlines_view::<DB>(&stored, None).unwrap();
            assert_eq!(task["deadlines"], deadlines);
            assert!(deadlines["start_to_close"].is_string() && deadlines["heartbeat"].is_string());

            let old_close = super::store::now() - chrono::Duration::days(1);
            let heartbeat = super::store::now() - chrono::Duration::seconds(1);
            // Retained prior-attempt fields must be overwritten, not copied.
            Self::query("UPDATE activity_executions SET exception=$1,closed_at=$2,last_heartbeat_at=$3 WHERE id=$4")
                .bind(result.to_string()).bind(DB::bind_time(old_close)).bind(DB::bind_time(heartbeat))
                .bind(activity_id).execute(&self.pool).await.unwrap();
            if legacy {
                Self::query("UPDATE activity_executions SET arguments=NULL,retry_policy=NULL WHERE id=$1")
                    .bind(activity_id).execute(&self.pool).await.unwrap();
            }
            // A separate Store has its own in-process queue; the database's
            // transition lock must still serialize an activity heartbeat.
            let held = self.begin().await.unwrap();
            let other = Store::<DB>::new(self.pool.clone());
            let beat = other.heartbeat_activity(task["task_id"].as_str().unwrap(),
                json!({"lease_owner":worker,"activity_attempt_id":task["activity_attempt_id"]}));
            tokio::pin!(beat);
            tokio::select! {
                outcome = &mut beat => panic!("heartbeat crossed an open transition: {outcome:?}"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
            }
            held.rollback().await.unwrap();
            let beat = beat.await.unwrap();
            assert_eq!(beat["heartbeat_recorded"], true);
            let before = Self::query("SELECT * FROM activity_executions WHERE id=$1")
                .bind(activity_id).fetch_one(&self.pool).await.unwrap();
            let before_payload = Self::activity_payload(&before).unwrap();
            let body = json!({"lease_owner":worker,"activity_attempt_id":task["activity_attempt_id"],"result":result});
            let (answer, counts) = super::sql_counts::measure(self.complete_activity(
                task["task_id"].as_str().unwrap(), body.clone(), None,
                super::carried_polls::Config {protocol:Some("1.20"),pages:Default::default(),default_wait:30})).await;
            assert_eq!(answer.unwrap()["recorded"], true);
            assert_eq!(counts.count("SELECT * FROM activity_executions WHERE id=$1"), 0,
                "completion must not reread the row it just updated");
            assert_eq!(counts.count("UPDATE activity_executions SET status='completed',result=$1,exception=NULL,closed_at=$2 WHERE id=$3"), 1);

            // The former readback is an independent stored-row reference.
            let (stored, reference_counts) = super::sql_counts::measure(async {
                // Counting begins at statement construction, not execution.
                Self::query("SELECT * FROM activity_executions WHERE id=$1")
                    .bind(activity_id).fetch_one(&self.pool).await
            }).await;
            assert_eq!(reference_counts.total(), 1);
            let stored = stored.unwrap();
            let reference = Self::activity_payload(&stored).unwrap();
            let row = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityCompleted'")
                .bind(run_id).fetch_one(&self.pool).await.unwrap();
            let mut history = DB::document_row(&row, "payload").unwrap();
            assert_eq!(history["activity_attempt_id"], task["activity_attempt_id"]);
            assert_eq!(history["attempt_number"], task["attempt_number"]);
            assert_eq!(history["result"], result);
            assert_eq!(history["payload_codec"], "avro");
            assert_eq!(history["task"]["id"], task["task_id"]);
            assert_eq!(history["task"]["lease_owner"], worker);
            for field in ["activity_attempt_id", "attempt_number", "result", "payload_codec", "task"] {
                history.as_object_mut().unwrap().remove(field);
            }
            assert_eq!(history, reference, "complete snapshot must equal the stored-row reference");
            assert_eq!(reference["activity"]["status"], "completed");
            assert!(reference["activity"]["exception"].is_null());
            assert_ne!(before_payload["activity"]["status"], reference["activity"]["status"]);
            assert_ne!(before_payload["activity"]["exception"], reference["activity"]["exception"]);
            assert_ne!(before_payload["activity"]["closed_at"], reference["activity"]["closed_at"]);
            assert_eq!(reference["activity"]["started_at"], before_payload["activity"]["started_at"]);
            assert_eq!(reference["activity"]["last_heartbeat_at"], before_payload["activity"]["last_heartbeat_at"]);
            assert_ne!(reference["activity"]["last_heartbeat_at"], json!(heartbeat));
            assert_eq!(reference["activity"].get("arguments").is_none(), legacy);
            assert_eq!(reference["activity"].get("retry_policy").is_none(), legacy);

            // Both identical and changed repeats keep ordinary stale-attempt semantics.
            let mut changed = body.clone();
            changed["result"] = json!({"codec":"avro","blob":input});
            for repeat in [body.clone(), changed] {
                let error = self.complete_activity(task["task_id"].as_str().unwrap(), repeat, None,
                    super::carried_polls::Config {protocol:Some("1.20"),pages:Default::default(),default_wait:30}).await.unwrap_err();
                match error {
                    super::RuntimeError::Protocol {status, response} => {
                        assert_eq!(status, axum::http::StatusCode::CONFLICT);
                        assert_eq!(response["reason"], "stale_attempt");
                        assert_eq!(response["recorded"], false);
                        assert_eq!(response["activity_status"], "completed");
                    }
                    other => panic!("unexpected repeat outcome: {other:?}"),
                }
            }
            assert_eq!(Self::scalar("SELECT COUNT(*) FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityCompleted'")
                .bind(run_id).fetch_one(&self.pool).await.unwrap(), 1);
        }
    }

    pub(super) async fn qualify_completion_waiting_status(&self) {
        let input = crate::codec::ValueCodec::new().unwrap()
            .encode(&crate::codec::Value::Array(vec![])).unwrap();
        self.register(json!({"worker_id":"waiting-status-worker","task_queue":"waiting-status",
            "runtime":"php","supported_workflow_types":["waiting-status"],"supported_activity_types":["waiting-status"]}),
            &super::QueryTaskConfig::default(),Some("1.20")).await.unwrap();
        let cases = [
            ("terminal",vec![json!({"type":"complete_workflow","result":{"codec":"avro","blob":input}})],false,"completed",0_usize),
            ("activity",vec![json!({"type":"schedule_activity","activity_type":"waiting-status",
                "arguments":{"codec":"avro","blob":input}})],false,"waiting",0),
            // A completion needs at least one command. A side effect changes
            // no run status itself, so only the final write can settle it.
            ("side-effect",vec![json!({"type":"record_side_effect","result":{"codec":"avro","blob":input}})],false,"waiting",1),
            ("already-waiting",vec![json!({"type":"record_side_effect","result":{"codec":"avro","blob":input}})],true,"waiting",0),
        ];
        for (name,commands,waiting,expected,updates) in cases {
            let run = self.start(json!({"workflow_id":format!("waiting-status-{name}"),
                "workflow_type":"waiting-status","task_queue":"waiting-status","input":{"codec":"avro","blob":input}}),
                BTreeMap::new(),None,None).await.unwrap();
            let run_id = run["run_id"].as_str().unwrap();
            let task = self.poll(json!({"worker_id":"waiting-status-worker","task_queue":"waiting-status","timeout_seconds":0}),
                "workflow","1.20").await.unwrap()["task"].clone();
            assert_eq!(task["run_id"],run_id);
            if waiting {
                Self::query("UPDATE workflow_runs SET status='waiting' WHERE id=$1")
                    .bind(run_id).execute(&self.pool).await.unwrap();
            }
            let (answer,count) = super::sql_counts::measure(self.complete_or_checkpoint(
                task["task_id"].as_str().unwrap(),json!({"lease_owner":"waiting-status-worker",
                    "workflow_task_attempt":task["workflow_task_attempt"],"commands":commands}),
                std::sync::Arc::new(tokio::sync::Semaphore::new(1)),Default::default(),None,
                super::carried_polls::Config {protocol:Some("1.20"),pages:Default::default(),default_wait:30},
                Default::default(),None,None)).await;
            let answer = answer.unwrap();
            assert_eq!(answer["recorded"],true);
            assert_eq!(answer["run_status"],expected);
            assert_eq!(count.count("UPDATE workflow_runs SET status='waiting' WHERE id=$1 AND status IN ('pending','running')"),updates,
                "only pending/running needs the final waiting write: {name}");
            if name == "activity" {
                assert_eq!(count.count_prefix("SELECT a.sequence,a.activity_type,r.workflow_instance_id"), 0,
                    "the wait projection must reuse the stored activity's scheduling snapshot");
                let wait = Self::query("SELECT w.workflow_instance_id,w.position,w.sequence,w.target_type,w.task_id,w.task_status,a.sequence AS activity_sequence,a.activity_type FROM workflow_run_waits w JOIN activity_executions a ON a.id=w.resume_source_id AND a.workflow_run_id=w.workflow_run_id WHERE w.workflow_run_id=$1 AND w.kind='activity'")
                    .bind(run_id).fetch_one(&self.pool).await.unwrap();
                let sequence = DB::number(&wait, "activity_sequence").unwrap();
                assert_eq!(DB::string(&wait, "workflow_instance_id").unwrap(), "waiting-status-activity");
                assert_eq!(DB::number(&wait, "sequence").unwrap(), sequence);
                assert_eq!(DB::number(&wait, "position").unwrap(), sequence - 1);
                assert_eq!(DB::string(&wait, "target_type").unwrap(), DB::string(&wait, "activity_type").unwrap());
                assert_eq!(DB::string(&wait, "task_id").unwrap(), answer["created_task_ids"][0]);
                assert_eq!(DB::string(&wait, "task_status").unwrap(), "ready");
            }
            let row = Self::query("SELECT status FROM workflow_runs WHERE id=$1").bind(run_id)
                .fetch_one(&self.pool).await.unwrap();
            assert_eq!(DB::string(&row,"status").unwrap(),expected);
        }
    }

    /// Server #1171: a sticky claim reuses the completion's run status and
    /// the guard's registration read; it rereads neither.
    pub(super) async fn qualify_sticky_completion_statements(&self) {
        let input = crate::codec::ValueCodec::new().unwrap()
            .encode(&crate::codec::Value::Array(vec![])).unwrap();
        let worker = "sticky-statements-worker";
        self.register(json!({"worker_id":worker,"task_queue":"sticky-statements","runtime":"php","build_id":"build-1",
            "supported_workflow_types":["sticky-statements"],"supported_activity_types":["sticky-statements"],
            "capabilities":["sticky_execution"],"process_metrics":{"memory_bytes":7},
            "capability_manifest":{"local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
                "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
                "sticky_execution":{"supported":true,"minimum_protocol_version":"1.18"}}}),
            &super::QueryTaskConfig::default(),Some("1.20")).await.unwrap();
        let cases = [
            ("open",json!({"type":"schedule_activity","activity_type":"sticky-statements",
                "arguments":{"codec":"avro","blob":input}}),"waiting",true),
            ("closed",json!({"type":"complete_workflow","result":{"codec":"avro","blob":input}}),"completed",false),
        ];
        let metrics = json!({"hit":3,"miss":1,"eviction":0,"forced_cold_replay":0});
        for (name,command,expected,retained) in cases {
            // The same completion with and without a claim: the claim adds
            // only its guard read and its two writes.
            let mut counts = Vec::new();
            for sticky in [false,true] {
                let run = self.start(json!({"workflow_id":format!("sticky-statements-{name}-{sticky}"),
                    "workflow_type":"sticky-statements","task_queue":"sticky-statements","input":{"codec":"avro","blob":input}}),
                    BTreeMap::new(),None,None).await.unwrap();
                let run_id = run["run_id"].as_str().unwrap();
                let task = self.poll(json!({"worker_id":worker,"task_queue":"sticky-statements","timeout_seconds":0}),
                    "workflow","1.20").await.unwrap()["task"].clone();
                assert_eq!(task["run_id"],run_id);
                let mut body = json!({"lease_owner":worker,"workflow_task_attempt":task["workflow_task_attempt"],
                    "commands":[command.clone()]});
                if sticky {
                    body["sticky_cache"] = json!({"worker_id":worker,"workflow_id":task["workflow_id"],"run_id":run_id,
                        "build_id":"build-1","ttl_seconds":300,"metrics":metrics});
                }
                let (answer,count) = super::sql_counts::measure(self.complete_or_checkpoint(
                    task["task_id"].as_str().unwrap(),body,
                    std::sync::Arc::new(tokio::sync::Semaphore::new(1)),Default::default(),None,
                    super::carried_polls::Config {protocol:Some("1.20"),pages:Default::default(),default_wait:30},
                    Default::default(),None,None)).await;
                let answer = answer.unwrap();
                assert_eq!(answer["recorded"],true,"{answer}");
                assert_eq!(answer["run_status"],expected);
                let row = Self::query("SELECT sticky_worker_id FROM workflow_runs WHERE id=$1").bind(run_id)
                    .fetch_one(&self.pool).await.unwrap();
                assert_eq!(DB::optional_string(&row,"sticky_worker_id").unwrap().as_deref(),
                    (sticky && retained).then_some(worker),"{name}/{sticky}");
                counts.push(count);
            }
            let [plain,sticky] = &counts[..] else { unreachable!() };
            assert_eq!(sticky.count("SELECT status FROM workflow_runs WHERE id=$1"),plain.count("SELECT status FROM workflow_runs WHERE id=$1"),
                "the claim must reuse the completion's run status: {name}");
            assert_eq!(sticky.count_prefix("SELECT process_metrics FROM workflow_worker_registrations"),0,
                "the claim must reuse the guard's registration read: {name}");
            assert_eq!(sticky.count("UPDATE workflow_runs SET sticky_worker_id=$1,sticky_until=$2 WHERE id=$3"),1);
            assert_eq!(sticky.count("UPDATE workflow_worker_registrations SET process_metrics=$1 WHERE namespace=$2 AND worker_id=$3"),1);
            const GUARD: &str = "SELECT capabilities,capability_manifest,build_id,sdk_version,process_metrics FROM workflow_worker_registrations";
            // Server #1683: the run snapshot answers the guard with the
            // transaction's registration row unless a write dropped it.
            let guard = if super::run_snapshot::configured() {
                assert_eq!(sticky.count_prefix(GUARD),0,"{name}");
                let fence = |counts: &super::sql_counts::Counts| counts.count(super::worker_poll_fence::FENCE_REGISTRATION);
                assert!(fence(sticky) <= fence(plain) + 1,"{name}");
                fence(sticky) - fence(plain)
            } else {
                assert_eq!(sticky.count_prefix(GUARD),1);
                1
            };
            assert_eq!(sticky.total(),plain.total()+2+guard,"a claim costs at most its guard read and two writes: {name}");
            let row = Self::query("SELECT process_metrics FROM workflow_worker_registrations WHERE worker_id=$1")
                .bind(worker).fetch_one(&self.pool).await.unwrap();
            let stored = DB::optional_document_row(&row,"process_metrics").unwrap().unwrap();
            assert_eq!(stored["sticky_cache"],metrics,"{stored}");
            assert_eq!(stored["memory_bytes"],7,"the claim keeps the registration's other metrics: {stored}");
        }
    }

    /// Server #1171: a workflow task's replay clock reads its opening events
    /// and the run's redrive count in one statement, and an unmarked start of
    /// a run some redrive names still proves no clock.
    pub(super) async fn qualify_replay_clock_statements(&self) {
        let input = crate::codec::ValueCodec::new().unwrap()
            .encode(&crate::codec::Value::Array(vec![])).unwrap();
        const OPENING: &str = "SELECT event_type,payload,workflow_command_id,(SELECT COUNT(*) FROM workflow_commands WHERE workflow_run_id=$1 AND command_type='redrive') AS redriven FROM workflow_history_events WHERE workflow_run_id=$2 AND sequence<=$3 ORDER BY sequence";
        for redriven in [false,true] {
            let queue = format!("replay-clock-statements-{redriven}");
            self.register(json!({"worker_id":queue,"task_queue":queue,"runtime":"php",
                "supported_workflow_types":["replay-clock-statements"],"supported_activity_types":[]}),
                &super::QueryTaskConfig::default(),Some("1.20")).await.unwrap();
            let run = self.start(json!({"workflow_id":queue,"workflow_type":"replay-clock-statements","task_queue":queue,
                "input":{"codec":"avro","blob":input}}),BTreeMap::new(),None,None).await.unwrap();
            let run_id = run["run_id"].as_str().unwrap();
            if redriven {
                let named = Self::query("UPDATE workflow_commands SET command_type='redrive' WHERE workflow_run_id=$1")
                    .bind(run_id).execute(&self.pool).await.unwrap();
                assert!(DB::affected(named) > 0);
            }
            let (task,count) = super::sql_counts::measure(self.poll(
                json!({"worker_id":queue,"task_queue":queue,"timeout_seconds":0}),"workflow","1.20")).await;
            let task = task.unwrap()["task"].clone();
            assert_eq!(task["run_id"],run_id);
            assert_eq!(count.count(OPENING),1);
            assert_eq!(count.count_prefix("SELECT COUNT(*) FROM workflow_commands"),0,"the redrive count rides with the opening events");
            if redriven {
                assert!(task.get("replay_clock").is_none(),"{task}");
            } else {
                assert_eq!(task["replay_clock"]["workflow_run_id"],run_id,"{task}");
            }
        }
    }

    pub(super) async fn qualify_authored_run_sequences(&self) {
        let input = crate::codec::ValueCodec::new().unwrap()
            .encode(&crate::codec::Value::Array(vec![])).unwrap();
        let run = self.start(json!({"workflow_id":"authored-counter-control","workflow_type":"authored-counter",
            "task_queue":"authored-counter","input":{"codec":"avro","blob":input}}), BTreeMap::new(), None, None).await.unwrap();
        let foreign = self.start(json!({"workflow_id":"authored-counter-foreign","workflow_type":"authored-counter",
            "task_queue":"authored-counter","input":{"codec":"avro","blob":input}}), BTreeMap::new(), None, None).await.unwrap();
        let run_id = run["run_id"].as_str().unwrap();
        // Physical counters, latest logical history, scope spans and redrive
        // all contribute independently. Control command order contributes none.
        let cases = [
            (vec![], vec![], vec![], None::<i64>, 1_i64, vec![], 0_i64),
            (vec![2_i64,7,3], vec![4_i64], vec![6_i64], None, 1, vec![], 7),
            (vec![2], vec![8,4], vec![6], None, 1, vec![], 8),
            (vec![2], vec![4], vec![6,9], None, 1, vec![], 9),
            (vec![0], vec![0], vec![0], Some(0), 1, vec![], 0),
            (vec![], vec![], vec![], Some(37), 1, vec![], 37),
            (vec![], vec![], vec![], None, 1,
                vec![("SignalWaitOpened", json!({"sequence":99})), ("ConditionWaitOpened", json!({"sequence":11}))], 11),
            (vec![], vec![], vec![], None, 1,
                vec![("VersionMarkerRecorded", json!({"sequence":12})), ("MemoUpserted", json!({"sequence":13})),
                    ("SideEffectRecorded", json!({"sequence":14})), ("SearchAttributesUpserted", json!({"sequence":15}))], 15),
            (vec![], vec![], vec![], None, 1,
                vec![("CancellationScopeOpened", json!({"sequence":17,"sequence_span":100})),
                    ("CancellationScopeDelivered", json!({"sequence":20,"sequence_span":4}))], 23),
            (vec![], vec![], vec![], None, 1,
                vec![("CancellationScopeDelivered", json!({"sequence":i64::MAX-1,"sequence_span":4}))], i64::MAX-1),
            (vec![], vec![], vec![], None, 2, vec![], 39),
        ];
        for (activities,timers,children,cancellation,run_number,events,expected) in cases {
            let mut tx = self.begin().await.unwrap();
            Self::query("UPDATE workflow_runs SET run_number=$1,cancellation_delivery_sequence=$2,last_command_sequence=1000000 WHERE id=$3")
                .bind(run_number).bind(DB::optional_integer(cancellation)).bind(run_id).execute(&mut *tx).await.unwrap();
            if run_number > 1 {
                Self::query("UPDATE workflow_history_events SET payload=$1 WHERE workflow_run_id=$2 AND event_type='WorkflowStarted'")
                    .bind(DB::document(&json!({"recovery_kind":"redrive","resume_step_sequence":40})))
                    .bind(run_id).execute(&mut *tx).await.unwrap();
            }
            for (value, owner) in activities.into_iter().map(|n| (n,run_id))
                .chain([(1000000,foreign["run_id"].as_str().unwrap())]) {
                Self::query("INSERT INTO activity_executions(id,workflow_run_id,sequence,activity_class,activity_type,status) VALUES ($1,$2,$3,'counter','counter','completed')")
                    .bind(super::store::id()).bind(owner).bind(value).execute(&mut *tx).await.unwrap();
            }
            for (value,owner) in timers.into_iter().map(|n| (n,run_id))
                .chain([(1000000,foreign["run_id"].as_str().unwrap())]) {
                Self::query("INSERT INTO workflow_run_timers(id,workflow_run_id,sequence,status,delay_seconds,fire_at) VALUES ($1,$2,$3,'fired',1,$4)")
                    .bind(super::store::id()).bind(owner).bind(value).bind(DB::bind_time(super::store::now()))
                    .execute(&mut *tx).await.unwrap();
            }
            for (value,owner,instance) in children.into_iter().map(|n| (n,run_id,run["workflow_id"].as_str().unwrap()))
                .chain([(1000000,foreign["run_id"].as_str().unwrap(),foreign["workflow_id"].as_str().unwrap())]) {
                Self::query("INSERT INTO workflow_child_calls(parent_workflow_run_id,parent_workflow_instance_id,sequence,child_workflow_type,child_workflow_class,scheduled_at) VALUES ($1,$2,$3,'counter','counter',$4)")
                    .bind(owner).bind(instance).bind(value).bind(DB::bind_time(super::store::now()))
                    .execute(&mut *tx).await.unwrap();
            }
            // These are stored-reader controls, not admission examples for
            // the wait/scope writers or their independent projections.
            // The physical column width differs by backend (INT4 on PostgreSQL).
            let first = DB::number(&Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1")
                .bind(run_id).fetch_one(&mut *tx).await.unwrap(),"last_history_sequence").unwrap();
            let count = i64::try_from(events.len()).unwrap();
            // Server #1683: a run without a wait or scope event skips that read.
            let waits = events.iter().any(|(kind,_)| super::store::AUTHORED_WAIT_SQL.contains(&format!("'{kind}'")));
            let scopes = events.iter().any(|(kind,_)| super::store::AUTHORED_SCOPES_SQL.contains(&format!("'{kind}'")));
            for (index,(kind,payload)) in events.into_iter().enumerate() {
                Self::query("INSERT INTO workflow_history_events(id,workflow_run_id,sequence,event_type,payload,recorded_at) VALUES ($1,$2,$3,$4,$5,$6)")
                    .bind(super::store::id()).bind(run_id).bind(first+i64::try_from(index).unwrap()+1)
                    .bind(kind).bind(DB::document(&payload)).bind(DB::bind_time(super::store::now()))
                    .execute(&mut *tx).await.unwrap();
            }
            Self::query("UPDATE workflow_runs SET last_history_sequence=$1 WHERE id=$2")
                .bind(first+count).bind(run_id).execute(&mut *tx).await.unwrap();
            let (actual, fast) = super::sql_counts::measure(Self::authored_sequence(&mut tx,run_id)).await;
            let (previous, old) = super::sql_counts::measure(Self::authored_sequence_reference(&mut tx,run_id)).await;
            assert_eq!(actual.unwrap(),expected);
            assert_eq!(previous.unwrap(),expected);
            assert_eq!(fast.count(super::store::AUTHORED_RUN_SQL),1);
            assert_eq!(fast.count(super::store::AUTHORED_WAIT_SQL),usize::from(waits));
            assert_eq!(fast.count(super::store::AUTHORED_SCOPES_SQL),usize::from(scopes));
            assert_eq!(old.total(),fast.total()+3+usize::from(!waits)+usize::from(!scopes)+2*usize::from(cancellation.is_some()),
                "four physical/run reads, the delivery and its worker become one, and history reads remain only for a run with those events");
            tx.rollback().await.unwrap();
        }
        // Server #2050: the first step after a group that was cancelled before
        // it was scheduled follows the whole span for PHP, Python and Rust,
        // and one sequence for Go and any other runtime. Once a member or a
        // step is recorded, every runtime gets the same count.
        let span = |sequence: i64, span: serde_json::Value| json!({"sequence":sequence,"call_kind":"parallel","sequence_span":span});
        for (runtime, members) in [("php",3), ("python",3), ("rust",3), ("go",1), ("typescript",1), ("other",1), ("gone",1)] {
            if runtime != "gone" {
                self.register(json!({"worker_id":format!("authored-{runtime}"),"task_queue":"authored-counter","runtime":runtime,
                    "supported_workflow_types":["authored-counter"],"supported_activity_types":[]}),
                    &super::QueryTaskConfig::default(), Some("1.20")).await.unwrap();
            }
            for (activities, delivered, payload, expected) in [
                (vec![], 5, span(5, json!(3)), 4 + members),
                (vec![4], 5, span(5, json!(3)), 4 + members),
                (vec![5,6,7], 5, span(5, json!(3)), 7),
                (vec![5,6,7,8], 5, span(5, json!(3)), 8),
                (vec![6], 5, span(5, json!(3)), 6),
                (vec![8], 5, span(5, json!(3)), 8),
                (vec![], 5, json!({"sequence":5,"call_kind":"timer"}), 5),
                (vec![1,2], 3, json!({"sequence":3,"call_kind":"selection_handle","operation_sequence":1,"operation_sequence_span":2}), 3),
                (vec![], 5, span(5, json!(i64::MAX)), 5),
            ] {
                let mut tx = self.begin().await.unwrap();
                Self::query("UPDATE workflow_runs SET run_number=1,cancellation_delivery_sequence=$1 WHERE id=$2")
                    .bind(delivered).bind(run_id).execute(&mut *tx).await.unwrap();
                Self::query("UPDATE workflow_tasks SET status='leased',lease_owner=$1 WHERE workflow_run_id=$2 AND task_type='workflow'")
                    .bind(format!("authored-{runtime}")).bind(run_id).execute(&mut *tx).await.unwrap();
                for sequence in &activities {
                    Self::query("INSERT INTO activity_executions(id,workflow_run_id,sequence,activity_class,activity_type,status) VALUES ($1,$2,$3,'counter','counter','completed')")
                        .bind(super::store::id()).bind(run_id).bind(*sequence).execute(&mut *tx).await.unwrap();
                }
                Self::query("INSERT INTO workflow_history_events(id,workflow_run_id,sequence,event_type,payload,recorded_at) VALUES ($1,$2,1000,'CooperativeCancellationDelivered',$3,$4)")
                    .bind(super::store::id()).bind(run_id).bind(DB::document(&payload)).bind(DB::bind_time(super::store::now()))
                    .execute(&mut *tx).await.unwrap();
                let (actual, fast) = super::sql_counts::measure(Self::authored_sequence(&mut tx,run_id)).await;
                assert_eq!(actual.unwrap(),expected,"{runtime} {activities:?} {payload}");
                assert_eq!(Self::authored_sequence_reference(&mut tx,run_id).await.unwrap(),expected,"{runtime} {activities:?} {payload}");
                assert_eq!(fast.total(),1,"a delivered cancellation adds no statement");
                tx.rollback().await.unwrap();
            }
        }
        let mut tx = self.begin().await.unwrap();
        let actual = Self::authored_sequence(&mut tx,"missing-counter-run").await.unwrap_err();
        let previous = Self::authored_sequence_reference(&mut tx,"missing-counter-run").await.unwrap_err();
        assert_eq!(actual.to_string(),previous.to_string());
        tx.rollback().await.unwrap();
    }

    pub(super) async fn qualify_transaction_run_tags(&self) {
        let input = crate::codec::ValueCodec::new().unwrap()
            .encode(&crate::codec::Value::Array(vec![])).unwrap();
        let run = self.start(json!({"workflow_id":"run-tags","workflow_type":"run-tags",
            "task_queue":"run-tags","input":{"codec":"avro","blob":input}}),BTreeMap::new(),None,None).await.unwrap();
        let foreign = self.start(json!({"workflow_id":"run-tags-other","workflow_type":"run-tags",
            "task_queue":"run-tags","input":{"codec":"avro","blob":input}}),BTreeMap::new(),None,None).await.unwrap();
        let run_id = run["run_id"].as_str().unwrap();
        Self::query("UPDATE workflow_runs SET priority=7,fairness_key=' raw λ ',fairness_weight=3,compatibility=' build ' WHERE id=$1")
            .bind(run_id).execute(&self.pool).await.unwrap();
        let read = "SELECT namespace,priority,fairness_key,fairness_weight,compatibility FROM workflow_runs WHERE id=$1";
        let mut tx = self.begin().await.unwrap();
        Self::active_run(&mut tx,run_id).await.unwrap();
        let (task,count) = super::sql_counts::measure(Self::create_task(&mut tx,run_id,"run-tags","workflow",json!({"own":"payload"}))).await;
        let task = task.unwrap();
        assert_eq!(count.count(read),0,"the authoritative active-run row supplies its tags");
        assert_eq!(count.total(),1,"only the original INSERT remains");
        let row = Self::query("SELECT namespace,priority,fairness_key,fairness_weight,compatibility,payload FROM workflow_tasks WHERE id=$1")
            .bind(&task).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(DB::string(&row,"namespace").unwrap(),self.namespace.as_ref());
        assert_eq!(DB::number(&row,"priority").unwrap(),7);
        assert_eq!(DB::optional_string(&row,"fairness_key").unwrap().as_deref(),Some(" raw λ "));
        assert_eq!(DB::number(&row,"fairness_weight").unwrap(),3);
        assert_eq!(DB::optional_string(&row,"compatibility").unwrap().as_deref(),Some(" build "));
        assert_eq!(DB::document_row(&row,"payload").unwrap(),json!({"own":"payload"}));
        let saved = tx.poll_savepoint().await.unwrap();
        Self::query("UPDATE workflow_runs SET priority=19 WHERE id=$1").bind(run_id).execute(&mut *tx).await.unwrap();
        Self::active_run(&mut tx,run_id).await.unwrap();
        assert_eq!(tx.run_tags[run_id].priority,19);
        let discarded = Self::create_task(&mut tx,run_id,"run-tags","activity",json!({})).await.unwrap();
        tx.rollback_poll_claim(saved).await.unwrap();
        assert!(tx.run_tags.is_empty(),"a rolled-back view cannot remain cached");
        assert!(Self::query("SELECT id FROM workflow_tasks WHERE id=$1").bind(discarded)
            .fetch_optional(&mut *tx).await.unwrap().is_none());
        let (task,count) = super::sql_counts::measure(Self::create_task(&mut tx,run_id,"run-tags","activity",json!({}))).await;
        let task = task.unwrap();
        assert_eq!(count.count(read),1,"rollback must force the original row read");
        let row = Self::query("SELECT priority FROM workflow_tasks WHERE id=$1").bind(task)
            .fetch_one(&mut *tx).await.unwrap();
        assert_eq!(DB::number(&row,"priority").unwrap(),7);
        let (_,count) = super::sql_counts::measure(Self::create_task(&mut tx,foreign["run_id"].as_str().unwrap(),"run-tags","workflow",json!({}))).await;
        assert_eq!(count.count(read),1,"another run cannot consume these tags");
        tx.rollback().await.unwrap();
        Self::query("UPDATE workflow_runs SET priority=13 WHERE id=$1").bind(run_id).execute(&self.pool).await.unwrap();
        let mut tx = self.begin().await.unwrap();
        let (task,count) = super::sql_counts::measure(Self::create_task(&mut tx,run_id,"run-tags","workflow",json!({}))).await;
        let task = task.unwrap();
        assert_eq!(count.count(read),1,"a fresh transaction starts with no cached view");
        let row = Self::query("SELECT priority FROM workflow_tasks WHERE id=$1").bind(task)
            .fetch_one(&mut *tx).await.unwrap();
        assert_eq!(DB::number(&row,"priority").unwrap(),13);
        assert!(Self::create_task(&mut tx,"missing-run-tags","run-tags","workflow",json!({})).await.is_err());
        tx.rollback().await.unwrap();
        if DB::PHP_CONNECTION == "sqlite" {
            let mut tx = self.begin().await.unwrap();
            Self::active_run(&mut tx,run_id).await.unwrap();
            Self::query("UPDATE workflow_runs SET priority='not-an-integer' WHERE id=$1")
                .bind(run_id).execute(&mut *tx).await.unwrap();
            Self::active_run(&mut tx,run_id).await.unwrap();
            assert!(!tx.run_tags.contains_key(run_id),"a failed seed must remove an earlier cached value");
            assert!(Self::create_task(&mut tx,run_id,"run-tags","workflow",json!({})).await.is_err());
            tx.rollback().await.unwrap();
        }
    }
    /// Re-projecting a stored summary updates its row in place (Server #1683).
    /// The checkpoint triggers watch every summary write, so a checkpoint row
    /// counts them: an update fires one trigger, where MySQL's former
    /// `REPLACE` deleted the row and inserted it again and fired two.
    async fn qualify_summary_projection_in_place(&self, run_id: &str) {
        let mut tx = self.begin().await.unwrap();
        Self::project_run_summary(&mut tx, run_id).await.unwrap();
        assert!(Self::projection_snapshot(&mut tx, run_id).await.unwrap().is_some(), "seed a stored summary first");
        Self::query("DELETE FROM dw_child_summary_checkpoints WHERE run_id=$1")
            .bind(run_id).execute(&mut *tx).await.unwrap();
        Self::query("INSERT INTO dw_child_summary_checkpoints(run_id,generation,verified_generation,history_sequence,group_id) VALUES ($1,0,0,0,'in-place')")
            .bind(run_id).execute(&mut *tx).await.unwrap();
        let before = Self::projection_snapshot(&mut tx, run_id).await.unwrap();
        let (projected, counts) = super::sql_counts::measure(Self::project_run_summary(&mut tx, run_id)).await;
        projected.unwrap();
        assert_eq!(counts.count(DB::SUMMARY_UPSERT_SQL), 1);
        assert_eq!(Self::projection_snapshot(&mut tx, run_id).await.unwrap(), before, "an unchanged run keeps its stored row");
        let generation = Self::scalar("SELECT generation FROM dw_child_summary_checkpoints WHERE run_id=$1")
            .bind(run_id).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(generation, 1, "one in-place update, not a delete and an insert ({})", DB::NAME);
        tx.rollback().await.unwrap();
    }
    pub(super) async fn qualify_summary_projection_bytes(&self) {
        let input = crate::codec::ValueCodec::new().unwrap()
            .encode(&crate::codec::Value::Array(vec![])).unwrap();
        let run = self.start(json!({"workflow_id":"projection-bytes","workflow_type":"projection",
            "task_queue":"projection","input":{"codec":"avro","blob":input}}), BTreeMap::new(), None, None).await.unwrap();
        let run_id = run["run_id"].as_str().unwrap();
        self.qualify_projection_census_passes(run_id,run["workflow_id"].as_str().unwrap()).await;
        // Keep transport classification far from a live clock boundary while
        // the two reference paths run one after another.
        Self::query("UPDATE workflow_tasks SET available_at='2035-01-01 00:00:00' WHERE workflow_run_id=$1")
            .bind(run_id).execute(&self.pool).await.unwrap();
        let mut tx = self.begin().await.unwrap();
        let (fast, old) = Self::compare_projection_bytes(&mut tx, run_id).await.unwrap();
        assert!(fast < old, "an ordinary ready run must issue fewer statements: {fast}/{old}");
        tx.rollback().await.unwrap();
        // Both insert and conflict paths compare every stored column with the
        // exact predecessor. Poison old nullable fields to prove they clear.
        for remove in [false,true] {
            let mut tx = self.begin().await.unwrap();
            if remove {
                Self::query("DELETE FROM workflow_run_summaries WHERE id=$1")
                    .bind(run_id).execute(&mut *tx).await.unwrap();
            } else {
                Self::query("UPDATE workflow_run_summaries SET wait_kind='stale',wait_reason='stale',open_wait_id='stale',resume_source_kind='stale',resume_source_id='stale',next_task_id='stale',next_task_type='stale',next_task_status='stale',next_task_at='2000-01-01 00:00:00',next_task_lease_expires_at='2000-01-01 00:00:00' WHERE id=$1")
                    .bind(run_id).execute(&mut *tx).await.unwrap();
            }
            Self::compare_projection_bytes(&mut tx, run_id).await.unwrap();
            tx.rollback().await.unwrap();
        }
        self.qualify_summary_projection_absence(run_id,run["workflow_id"].as_str().unwrap()).await;
        self.qualify_summary_projection_in_place(run_id).await;
        // Every column is compared on the same database/transaction. These
        // are stored-row classifier controls, not producer/admission claims.
        for sql in [
            "UPDATE workflow_tasks SET status='leased',lease_owner='projection',lease_expires_at='2035-01-01 00:00:00' WHERE workflow_run_id=$1",
            "UPDATE workflow_tasks SET status='leased',lease_owner='projection',lease_expires_at='2000-01-01 00:00:00' WHERE workflow_run_id=$1",
            "UPDATE workflow_tasks SET repair_count=1 WHERE workflow_run_id=$1",
            "UPDATE workflow_tasks SET status='completed' WHERE workflow_run_id=$1",
            "UPDATE workflow_runs SET compatibility='unqualified' WHERE id=$1",
            "UPDATE workflow_runs SET status='completed',closed_reason='completed',closed_at='2035-01-01 00:00:00' WHERE id=$1",
        ] {
            let mut tx = self.begin().await.unwrap();
            Self::query(sql).bind(run_id).execute(&mut *tx).await.unwrap();
            Self::compare_projection_bytes(&mut tx, run_id).await.unwrap();
            tx.rollback().await.unwrap();
        }
        let mut tx = self.begin().await.unwrap();
        Self::query("UPDATE workflow_tasks SET status='failed',payload=$1,last_error='retained replay error' WHERE workflow_run_id=$2")
            .bind(DB::document(&json!({"replay_blocked":true,"replay_blocked_reason":"worker_reported_replay_failure"})))
            .bind(run_id).execute(&mut *tx).await.unwrap();
        Self::compare_projection_bytes(&mut tx, run_id).await.unwrap();
        tx.rollback().await.unwrap();
        for (kind, status, source, available) in [
            ("other", "open", "pending", false),
            ("condition", "resolved", "timed_out", false),
            ("signal", "resolved", "timed_out", false),
            ("condition", "resolved", "satisfied", true),
            ("timer", "resolved", "fired", true),
            ("activity", "resolved", "completed", true),
            ("child", "resolved", "completed", false),
            ("update", "resolved", "completed", false),
        ] {
            let mut tx = self.begin().await.unwrap();
            Self::query("INSERT INTO workflow_run_waits(id,workflow_run_id,workflow_instance_id,wait_id,position,kind,status,source_status) VALUES ($1,$2,$3,'census-control',0,$4,$5,$6)")
                .bind(super::store::id()).bind(run_id).bind(run["workflow_id"].as_str().unwrap())
                .bind(kind).bind(status).bind(source).execute(&mut *tx).await.unwrap();
            Self::compare_projection_bytes(&mut tx, run_id).await.unwrap();
            assert_eq!(Self::scalar("SELECT COUNT(*) FROM workflow_run_summaries WHERE id=$1").bind(run_id).fetch_one(&mut *tx).await.unwrap() != 0,
                available, "{kind}/{status}/{source}");
            tx.rollback().await.unwrap();
        }
        self.register(json!({"worker_id":"projection-worker","task_queue":"projection-activity","runtime":"php",
            "supported_workflow_types":["projection-activity"],"supported_activity_types":["projection-activity"]}),
            &super::QueryTaskConfig::default(), Some("1.20")).await.unwrap();
        let input = crate::codec::ValueCodec::new().unwrap()
            .encode(&crate::codec::Value::Array(vec![])).unwrap();
        let activity_run = self.start(json!({"workflow_id":"projection-activity","workflow_type":"projection-activity",
            "task_queue":"projection-activity","input":{"codec":"avro","blob":input}}), BTreeMap::new(), None, None).await.unwrap();
        let task = self.poll(json!({"worker_id":"projection-worker","task_queue":"projection-activity","timeout_seconds":0}), "workflow", "1.20").await.unwrap()["task"].clone();
        self.complete_or_checkpoint(task["task_id"].as_str().unwrap(), json!({"lease_owner":"projection-worker",
            "workflow_task_attempt":task["workflow_task_attempt"],"commands":[{"type":"schedule_activity",
                "activity_type":"projection-activity","arguments":{"codec":"avro","blob":input}}]}),
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)), Default::default(), None, super::carried_polls::Config { protocol: Some("1.20"), pages: Default::default(), default_wait: 30 }, Default::default(), None, None).await.unwrap();
        let mut tx = self.begin().await.unwrap();
        let run_id = activity_run["run_id"].as_str().unwrap();
        Self::query("UPDATE workflow_tasks SET available_at='2035-01-01 00:00:00' WHERE workflow_run_id=$1")
            .bind(run_id).execute(&mut *tx).await.unwrap();
        Self::compare_projection_bytes(&mut tx, run_id).await.unwrap();
        // A genuine scheduled activity's history still requires its wait,
        // even when the census proves there is no corresponding stored row.
        Self::query("DELETE FROM workflow_run_waits WHERE workflow_run_id=$1 AND kind='activity'")
            .bind(run_id).execute(&mut *tx).await.unwrap();
        Self::compare_projection_bytes(&mut tx, run_id).await.unwrap();
        assert_eq!(Self::scalar("SELECT COUNT(*) FROM workflow_run_summaries WHERE id=$1").bind(run_id).fetch_one(&mut *tx).await.unwrap(), 0);
        tx.rollback().await.unwrap();
    }
}

#[tokio::test]
async fn sqlite_activity_completion_snapshot_skips_readback() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(dir.path().join("completion-snapshot.sqlite").to_str().unwrap()).await.unwrap());
    store.qualify_activity_completion_without_readback().await;
    store.close().await;
}

#[tokio::test]
async fn sqlite_poll_cache_writes_use_one_statement_and_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::<sqlx::Sqlite>::new(super::sqlite::open(dir.path().join("writes.sqlite").to_str().unwrap()).await.unwrap());
    store.qualify_completion_waiting_status().await;
    store.qualify_sticky_completion_statements().await;
    store.qualify_replay_clock_statements().await;
    store.qualify_authored_run_sequences().await;
    store.qualify_transaction_run_tags().await;
    store.qualify_query_poll_cache_writes().await;
    store.qualify_workflow_poll_cache_writes().await;
    store.qualify_summary_projection_bytes().await;
    store.qualify_summary_history_pages().await;
    store.qualify_summary_fold_cache().await;
    store.close().await;
}
