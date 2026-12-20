//! Adversarial multi-replica concurrent race tests against the live HTTP
//! Server and database (Server #1850).
//!
//! Each test opens two independent `Runtime` instances (`node_a`, `node_b`)
//! over the same `TestDatabase` (SQLite, PostgreSQL, or MySQL/MariaDB) and
//! fires barrier-synchronized request storms across both replicas, verifying
//! the exact safety invariants that the serialized Lean models assume the
//! database lock upholds:
//! - at most one worker claims and settles any task attempt;
//! - forged tokens and non-holders never slip through a race;
//! - at most one keyed command is admitted per `request_id`;
//! - staged patch markers are recorded at most once with a valid version;
//! - history event sequences stay strictly contiguous with zero corruption.

use super::*;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::Barrier;

const PROTOCOL: &str = "1.20";
const TURNS_PROTOCOL: &str = "1.24";
const LEASE_TOKEN: &str = "lease_registration_token";

async fn assert_contiguous_history(app: &Router, workflow_id: &str, run_id: &str, context: &str) -> Vec<Value> {
    let history = run_history(app, &json!(workflow_id), &json!(run_id)).await;
    let events = history.as_array().expect("history array").clone();
    assert!(!events.is_empty(), "{context}: empty history");
    for (idx, event) in events.iter().enumerate() {
        assert_eq!(
            event["sequence"].as_i64(),
            Some((idx + 1) as i64),
            "{context}: non-contiguous history at index {idx}: {history}"
        );
    }
    events
}

async fn register_with_token(app: &Router, worker: &str) -> String {
    let (status, body) = request_protocol(
        app,
        "POST",
        "/api/worker/register",
        json!({"worker_id":worker,"task_queue":"test","runtime":"rust",
            "supported_workflow_types":["echo"],"supported_activity_types":["act"],
            "capabilities":[LEASE_TOKEN]}),
        PROTOCOL,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "register {worker}: {body}");
    body["registration_token"].as_str().unwrap().to_owned()
}

/// Races 6 concurrent polls across two Server replicas for one activity task,
/// then fires a simultaneous settlement + heartbeat + forged-credential +
/// re-registration/cancel storm on that exact leased attempt.
#[tokio::test]
async fn concurrent_activity_lease_storm_settles_at_most_once() {
    for round in 0..6 {
        let database = TestDatabase::new().await;
        let node_a = database.open().await.unwrap();
        let node_b = database.open().await.unwrap();
        let app_a = router(node_a.clone());
        let app_b = router(node_b.clone());
        let workflow_id = format!("race-lease-{round}");

        let started = start(&app_a, &workflow_id).await;
        let run_id = started["run_id"].as_str().unwrap().to_owned();
        register(&app_a, "setup", json!(["echo"]), json!([])).await;
        let wf_task = poll(&app_a, "setup", "workflow").await;
        let schedule = json!({"type":"schedule_activity","activity_type":"act",
            "arguments":envelope(Payload::Array(vec![])),
            "retry_policy":{"max_attempts":5,"backoff_seconds":[0]}});
        let (status, body) = finish_task(&app_a, &wf_task, json!([schedule])).await;
        assert_eq!(status, StatusCode::OK, "round {round}: {body}");

        // Register 6 workers across both replicas.
        let mut workers = Vec::new();
        for i in 0..6 {
            let name = format!("w{i}");
            let app = if i % 2 == 0 { &app_a } else { &app_b };
            let token = register_with_token(app, &name).await;
            workers.push((name, token));
        }

        // Phase 1: 6-way barrier-synchronized poll race across both nodes.
        let poll_barrier = Arc::new(Barrier::new(workers.len()));
        let mut poll_handles = Vec::new();
        for (i, (name, token)) in workers.iter().cloned().enumerate() {
            let app = if i % 2 == 0 { app_a.clone() } else { app_b.clone() };
            let barrier = poll_barrier.clone();
            poll_handles.push(tokio::spawn(async move {
                barrier.wait().await;
                let (status, body) = request_protocol(
                    &app,
                    "POST",
                    "/api/worker/activity-tasks/poll",
                    json!({"worker_id":name,"task_queue":"test","timeout_seconds":0,
                        "poll_request_id":format!("race-poll-{round}-{i}"),
                        "registration_token":token}),
                    PROTOCOL,
                )
                .await;
                (name, token, status, body)
            }));
        }

        let mut winners = Vec::new();
        for handle in poll_handles {
            let (name, token, status, body) = handle.await.unwrap();
            assert_eq!(status, StatusCode::OK, "round {round} poll {name}: {body}");
            if body["task"].is_object() {
                winners.push((name, token, body["task"].clone()));
            }
        }
        assert_eq!(
            winners.len(),
            1,
            "round {round}: expected exactly 1 poll winner, got {}",
            winners.len()
        );
        let (holder, holder_token, task) = winners.pop().unwrap();
        let (other_worker, other_token) = workers
            .iter()
            .find(|(w, _)| *w != holder)
            .cloned()
            .unwrap();
        let task_id = task["task_id"].as_str().unwrap().to_owned();
        let attempt_id = task["activity_attempt_id"].clone();

        // Phase 2: 8-way simultaneous settlement + heartbeat + spoof + rotation/close storm.
        let storm_barrier = Arc::new(Barrier::new(8));
        let mut storm = Vec::new();

        // 2x holder complete
        for idx in 0..2 {
            let app = if idx == 0 { app_a.clone() } else { app_b.clone() };
            let barrier = storm_barrier.clone();
            let path = format!("/api/worker/activity-tasks/{task_id}/complete");
            let body = json!({"lease_owner":holder,"registration_token":holder_token,
                "activity_attempt_id":attempt_id,"result":envelope(Payload::Long(idx))});
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let (status, ans) = request_protocol(&app, "POST", &path, body, PROTOCOL).await;
                ("holder_complete", status, ans)
            }));
        }
        // 2x holder non-retryable fail
        for idx in 0..2 {
            let app = if idx == 0 { app_b.clone() } else { app_a.clone() };
            let barrier = storm_barrier.clone();
            let path = format!("/api/worker/activity-tasks/{task_id}/fail");
            let body = json!({"lease_owner":holder,"registration_token":holder_token,
                "activity_attempt_id":attempt_id,
                "failure":{"type":"RuntimeException","message":"race fail","non_retryable":true}});
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let (status, ans) = request_protocol(&app, "POST", &path, body, PROTOCOL).await;
                ("holder_fail", status, ans)
            }));
        }
        // 1x holder heartbeat
        {
            let app = app_a.clone();
            let barrier = storm_barrier.clone();
            let path = format!("/api/worker/activity-tasks/{task_id}/heartbeat");
            let body = json!({"lease_owner":holder,"registration_token":holder_token,
                "activity_attempt_id":attempt_id});
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let (status, ans) = request_protocol(&app, "POST", &path, body, PROTOCOL).await;
                ("holder_heartbeat", status, ans)
            }));
        }
        // 1x non-holder complete
        {
            let app = app_b.clone();
            let barrier = storm_barrier.clone();
            let path = format!("/api/worker/activity-tasks/{task_id}/complete");
            let body = json!({"lease_owner":other_worker,"registration_token":other_token,
                "activity_attempt_id":attempt_id,"result":envelope(Payload::Null)});
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let (status, ans) = request_protocol(&app, "POST", &path, body, PROTOCOL).await;
                ("other_complete", status, ans)
            }));
        }
        // 1x spoofed holder name + other worker's token (GHSA-jf6c / GHSA-mp5g)
        {
            let app = app_a.clone();
            let barrier = storm_barrier.clone();
            let path = format!("/api/worker/activity-tasks/{task_id}/complete");
            let body = json!({"lease_owner":holder,"registration_token":other_token,
                "activity_attempt_id":attempt_id,"result":envelope(Payload::Null)});
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let (status, ans) = request_protocol(&app, "POST", &path, body, PROTOCOL).await;
                ("spoof_complete", status, ans)
            }));
        }
        // 1x disruptor: token rotation on even rounds, direct cancel/terminate on odd rounds
        {
            let app = app_b.clone();
            let barrier = storm_barrier.clone();
            let wf = workflow_id.clone();
            let h = holder.clone();
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                if round % 2 == 0 {
                    let (status, ans) = request_protocol(
                        &app,
                        "POST",
                        "/api/worker/register",
                        json!({"worker_id":h,"task_queue":"test","runtime":"rust",
                            "supported_workflow_types":["echo"],"supported_activity_types":["act"],
                            "capabilities":[LEASE_TOKEN]}),
                        PROTOCOL,
                    )
                    .await;
                    ("reregister", status, ans)
                } else {
                    let route = if round % 4 == 1 { "cancel" } else { "terminate" };
                    let (status, ans) = request(
                        &app,
                        "POST",
                        &format!("/api/workflows/{wf}/{route}"),
                        json!({"reason":"race disruptor"}),
                    )
                    .await;
                    ("close_run", status, ans)
                }
            }));
        }

        let mut recorded_completes = 0usize;
        let mut recorded_fails = 0usize;
        let mut run_closed = false;

        for handle in storm {
            let (label, status, ans) = handle.await.unwrap();
            assert!(
                !status.is_server_error(),
                "round {round} {label}: unexpected 5xx {status}: {ans}"
            );
            let recorded = status.is_success() && ans["recorded"] != false;
            match label {
                "holder_complete" if recorded => recorded_completes += 1,
                "holder_fail" if recorded => recorded_fails += 1,
                "other_complete" | "spoof_complete" => {
                    assert!(
                        !recorded,
                        "round {round} {label} MUST NOT succeed: {status} {ans}"
                    );
                }
                "close_run" if status.is_success() => run_closed = true,
                _ => {}
            }
        }

        assert!(
            recorded_completes + recorded_fails <= 1,
            "round {round}: at-most-once violated! completes={recorded_completes} fails={recorded_fails}"
        );

        let events = assert_contiguous_history(&app_a, &workflow_id, &run_id, &format!("round {round}")).await;
        let terminal_activity_events = events
            .iter()
            .filter(|e| {
                matches!(
                    e["event_type"].as_str(),
                    Some("ActivityCompleted" | "ActivityFailed" | "ActivityCancelled")
                )
            })
            .count();
        assert!(
            terminal_activity_events <= 1,
            "round {round}: multiple terminal activity events in history: {events:?}"
        );
        if run_closed {
            let open_tasks = task_retry::rows(
                &database,
                "SELECT COUNT(*) FROM workflow_tasks WHERE status IN ('ready','leased')",
            )
            .await;
            assert_eq!(
                open_tasks, 0,
                "round {round}: closed run leaked {open_tasks} open tasks"
            );
        }

        node_a.close().await;
        node_b.close().await;
        database.remove().await;
    }
}

/// Fires 12 concurrent keyed signals (6 with intent A, 6 with conflicting
/// intent B) plus an optional concurrent cancel across two replicas, verifying
/// single-winner admission, exact `command_id` consistency, and DB uniqueness.
#[tokio::test]
async fn concurrent_keyed_signal_storm_admits_at_most_once_per_key() {
    for round in 0..6 {
        let database = TestDatabase::new().await;
        let node_a = database.open().await.unwrap();
        let node_b = database.open().await.unwrap();
        let app_a = router(node_a.clone());
        let app_b = router(node_b.clone());
        let workflow_id = format!("race-receipt-{round}");

        let started = start(&app_a, &workflow_id).await;
        let run_id = started["run_id"].as_str().unwrap().to_owned();

        let with_cancel = round % 2 == 1;
        let total_tasks = 12 + usize::from(with_cancel);
        let barrier = Arc::new(Barrier::new(total_tasks));
        let mut handles = Vec::new();

        for i in 0..12 {
            let app = if i % 2 == 0 { app_a.clone() } else { app_b.clone() };
            let barrier = barrier.clone();
            let wf = workflow_id.clone();
            let intent_group = if i < 6 { 1_i64 } else { 2_i64 };
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                let body = json!({
                    "request_id": "race-key",
                    "input": envelope(Payload::Array(vec![Payload::Long(intent_group)]))
                });
                let (status, ans) = request(
                    &app,
                    "POST",
                    &format!("/api/workflows/{wf}/signal/approve"),
                    body,
                )
                .await;
                (Some(intent_group), status, ans)
            }));
        }

        if with_cancel {
            let app = app_b.clone();
            let barrier = barrier.clone();
            let wf = workflow_id.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                let (status, ans) = request(
                    &app,
                    "POST",
                    &format!("/api/workflows/{wf}/cancel"),
                    json!({"reason":"race cancel"}),
                )
                .await;
                (None, status, ans)
            }));
        }

        let mut accepted_cmds: Vec<(i64, String)> = Vec::new();
        let mut retained_cmds: Vec<(i64, String)> = Vec::new();
        let mut conflict_cmds: Vec<(i64, String)> = Vec::new();
        let mut rejected_count = 0usize;

        for handle in handles {
            let (group, status, ans) = handle.await.unwrap();
            assert!(
                !status.is_server_error(),
                "round {round} group={group:?}: unexpected 5xx {status}: {ans}"
            );
            let Some(group) = group else {
                continue;
            };
            let cmd = ans["command_id"]
                .as_str()
                .or(ans["retained_command_id"].as_str())
                .map(str::to_owned);
            if status.is_success() && ans["retained"] == true {
                retained_cmds.push((group, cmd.expect("retained command_id")));
            } else if status.is_success() && ans["outcome"] == "signal_received" {
                accepted_cmds.push((group, cmd.expect("accepted command_id")));
            } else if status == StatusCode::CONFLICT && ans["reason"] == "request_id_conflict" {
                conflict_cmds.push((group, cmd.expect("conflict retained_command_id")));
            } else if ans["outcome"] == "rejected_not_active" {
                rejected_count += 1;
            } else {
                panic!("round {round} group={group}: unexpected signal answer {status}: {ans}");
            }
        }

        assert!(
            accepted_cmds.len() <= 1,
            "round {round}: at-most-one admission violated! accepted={accepted_cmds:?}"
        );
        if let Some((winning_group, winning_cmd)) = accepted_cmds.first() {
            // Every retained response must belong to the winning intent group
            // and cite the exact winning command_id.
            for (g, c) in &retained_cmds {
                assert_eq!(g, winning_group, "round {round}: wrong group retained");
                assert_eq!(c, winning_cmd, "round {round}: retained wrong command_id");
            }
            // Every conflict response must belong to the losing intent group
            // and cite the exact winning command_id.
            for (g, c) in &conflict_cmds {
                assert_ne!(g, winning_group, "round {round}: winning group conflicted");
                assert_eq!(c, winning_cmd, "round {round}: conflict named wrong command_id");
            }
            assert_eq!(
                1 + retained_cmds.len() + conflict_cmds.len() + rejected_count,
                12,
                "round {round}: accounted responses"
            );
        } else {
            // If cancel won before any signal was admitted, every signal must
            // have been rejected without reserving the key.
            assert!(with_cancel, "round {round}: no signal admitted without cancel");
            assert!(retained_cmds.is_empty() && conflict_cmds.is_empty());
            assert_eq!(rejected_count, 12);
        }

        let reserved_rows = task_retry::rows(
            &database,
            "SELECT COUNT(*) FROM workflow_commands WHERE command_type='signal' AND request_id IS NOT NULL",
        )
        .await;
        assert_eq!(
            reserved_rows,
            accepted_cmds.len() as i64,
            "round {round}: workflow_commands rows for reserved signal key"
        );
        assert_contiguous_history(&app_a, &workflow_id, &run_id, &format!("round {round}")).await;

        node_a.close().await;
        node_b.close().await;
        database.remove().await;
    }
}

/// Races staged-patch activation against an unready worker registration and
/// concurrent workflow marker writes across two replicas, asserting marker
/// uniqueness, valid version values (`-1` or `1`), and contiguous history.
#[tokio::test]
async fn concurrent_staged_patch_activation_and_recording_preserves_safety() {
    for round in 0..4 {
        let database = TestDatabase::new().await;
        let node_a = database.open().await.unwrap().with_workflow_turn_negotiation();
        let node_b = database.open().await.unwrap().with_workflow_turn_negotiation();
        let app_a = router(node_a.clone());
        let app_b = router(node_b.clone());
        let queue = format!("race-versioning-{round}");
        let workflow_id = format!("race-versioning-wf-{round}");

        let (status, started) = request(
            &app_a,
            "POST",
            "/api/workflows",
            json!({"workflow_id":workflow_id,"workflow_type":"echo","task_queue":queue,
                "input":envelope(Payload::Array(vec![]))}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "round {round}: {started}");
        let run_id = started["run_id"].as_str().unwrap().to_owned();

        let register_manifest = |worker: &str, patches: Value| {
            json!({
                "worker_id": worker,
                "task_queue": queue,
                "runtime": "python",
                "supported_workflow_types": ["echo"],
                "supported_activity_types": [],
                "capability_manifest": {
                    "local_activities": {"supported": false, "minimum_protocol_version": "1.18"},
                    "worker_sessions": {"supported": false, "minimum_protocol_version": "1.18"},
                    "sticky_execution": {"supported": false, "minimum_protocol_version": "1.18"},
                    "workflow_task_turns": {"supported": true, "minimum_protocol_version": "1.24"},
                    "staged_workflow_patches": {"supported": true, "minimum_protocol_version": "1.24"},
                },
                "supported_patch_ids": patches,
            })
        };

        // Register ready worker-1 and stage patch "p1".
        let (status, body) = request_protocol(
            &app_a,
            "POST",
            "/api/worker/register",
            register_manifest("worker-1", json!(["p1"])),
            PROTOCOL,
        )
        .await;
        assert!(status.is_success(), "round {round}: {body}");

        let (status, body) = request(
            &app_a,
            "POST",
            &format!("/api/task-queues/{queue}/staged-workflow-patches"),
            json!({"change_id": "p1"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "round {round}: {body}");

        // Claim the workflow task on worker-1 before the race so frozen state
        // is captured, then race activation, an unready worker-2 registering,
        // and two competing completions (version 1 vs version -1).
        let (status, polled) = request_protocol(
            &app_a,
            "POST",
            "/api/worker/workflow-tasks/poll",
            json!({"worker_id":"worker-1","task_queue":queue,"timeout_seconds":0}),
            TURNS_PROTOCOL,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "round {round}: {polled}");
        let task = polled["task"].clone();
        assert!(task.is_object(), "round {round}: expected task");

        let barrier = Arc::new(Barrier::new(4));
        let mut storm = Vec::new();

        // 1. Activate "p1"
        {
            let app = app_a.clone();
            let barrier = barrier.clone();
            let q = queue.clone();
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let (status, ans) = request(
                    &app,
                    "POST",
                    &format!("/api/task-queues/{q}/staged-workflow-patches/activate"),
                    json!({"change_id": "p1"}),
                )
                .await;
                ("activate", status, ans)
            }));
        }
        // 2. Register unready worker-2 (declares [])
        {
            let app = app_b.clone();
            let barrier = barrier.clone();
            let body = register_manifest("worker-2", json!([]));
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let (status, ans) =
                    request_protocol(&app, "POST", "/api/worker/register", body, PROTOCOL).await;
                ("register_unready", status, ans)
            }));
        }
        // 3 & 4. Competing version 1 and version -1 marker completions from worker-1
        for (idx, version) in [(0, 1_i64), (1, -1_i64)] {
            let app = if idx == 0 { app_a.clone() } else { app_b.clone() };
            let barrier = barrier.clone();
            let t = task.clone();
            let path = format!(
                "/api/worker/workflow-tasks/{}/complete",
                t["task_id"].as_str().unwrap()
            );
            let commands = json!([
                {"type":"record_version_marker","change_id":"p1","version":version,"min_supported":-1,"max_supported":1},
                {"type":"open_signal_wait","signal_name":"finish"}
            ]);
            let mut body = completion(&t, commands);
            body["lease_owner"] = json!("worker-1");
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let (status, ans) =
                    request_protocol(&app, "POST", &path, body, TURNS_PROTOCOL).await;
                (if version == 1 { "record_v1" } else { "record_v_neg1" }, status, ans)
            }));
        }

        let mut v1_accepted = false;
        let mut v_neg1_accepted = false;
        for handle in storm {
            let (label, status, ans) = handle.await.unwrap();
            assert!(
                !status.is_server_error(),
                "round {round} {label}: unexpected 5xx {status}: {ans}"
            );
            if status.is_success() && ans["recorded"] != false {
                match label {
                    "record_v1" => v1_accepted = true,
                    "record_v_neg1" => v_neg1_accepted = true,
                    _ => {}
                }
            }
        }

        // Because the task was claimed while "p1" was inactive, the frozen claim
        // invariant forbids recording version 1 even if activation raced in!
        assert!(
            !v1_accepted,
            "round {round}: version 1 recorded on a turn claimed while inactive!"
        );
        assert!(
            !(v1_accepted && v_neg1_accepted),
            "round {round}: both versions accepted on the same turn!"
        );

        let events = assert_contiguous_history(&app_a, &workflow_id, &run_id, &format!("round {round}")).await;
        let mut seen_changes = HashSet::new();
        for event in &events {
            if event["event_type"] == "VersionMarkerRecorded" {
                let change = event["payload"]["change_id"].as_str().unwrap().to_owned();
                let ver = event["payload"]["version"].as_i64().unwrap();
                assert!(
                    ver == -1 || ver == 1,
                    "round {round}: unexpected marker version {ver}: {event}"
                );
                assert!(
                    seen_changes.insert(change.clone()),
                    "round {round}: duplicate version marker for {change}: {events:?}"
                );
            }
        }

        node_a.close().await;
        node_b.close().await;
        database.remove().await;
    }
}

/// Fires 8 concurrent `POST /api/workflows/{id}/update/set` requests across
/// two Server replicas sharing duplicate `request_id`s (same intent and
/// conflicting intent) while a worker polls and applies accepted updates.
/// Asserts zero 5xx, single winner per `request_id`, zero duplicate
/// `UpdateAccepted` / `UpdateApplied` per `update_id`, and contiguous history.
#[tokio::test]
async fn concurrent_workflow_update_admission_and_dedup_storm() {
    for round in 0..4 {
        let database = TestDatabase::new().await;
        let node_a = database.open().await.unwrap();
        let node_b = database.open().await.unwrap();
        let app_a = router(node_a.clone());
        let app_b = router(node_b.clone());

        let workflow_id = format!("race-update-storm-{round}");
        update_worker(&app_a, "race-upd-worker").await;
        let started = start(&app_a, &workflow_id).await;
        let run_id = started["run_id"].as_str().unwrap().to_owned();
        open_update_wait(&app_a, "race-upd-worker").await;

        let barrier = Arc::new(Barrier::new(8));
        let mut storm = Vec::new();
        for idx in 0..8usize {
            let app = if idx % 2 == 0 { app_a.clone() } else { app_b.clone() };
            let barrier = barrier.clone();
            let wf = workflow_id.clone();
            let key = format!("upd-key-{}", idx % 2);
            let arg = if idx < 4 { 10_i64 } else { 20_i64 };
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let (status, ans) = request(
                    &app,
                    "POST",
                    &format!("/api/workflows/{wf}/update/set"),
                    json!({
                        "input": envelope(Payload::Array(vec![Payload::Long(arg)])),
                        "request_id": key,
                        "wait_for": "accepted"
                    }),
                )
                .await;
                (key, arg, status, ans)
            }));
        }

        let mut winners: std::collections::HashMap<String, (i64, String)> = std::collections::HashMap::new();
        for handle in storm {
            let (key, arg, status, ans) = handle.await.unwrap();
            assert!(!status.is_server_error(), "round {round} key {key}: 5xx {status}: {ans}");
            if status.is_success() {
                let uid = ans["update_id"].as_str().expect("update_id").to_owned();
                if let Some((prev_arg, prev_uid)) = winners.get(&key) {
                    assert_eq!(prev_uid, &uid, "round {round} key {key}: split update_id");
                    assert_eq!(*prev_arg, arg, "round {round} key {key}: conflicting arg admitted!");
                } else {
                    winners.insert(key, (arg, uid));
                }
            } else {
                assert_eq!(
                    (status, ans["reason"].as_str()),
                    (StatusCode::CONFLICT, Some("request_id_conflict")),
                    "round {round} key {key}: unexpected rejection {status} {ans}"
                );
            }
        }
        assert_eq!(winners.len(), 2, "round {round}: expected one winner per key");

        for _ in 0..2 {
            let task = poll(&app_b, "race-upd-worker", "workflow").await;
            assert!(task.is_object(), "round {round}: expected update workflow task");
            let uid = task["workflow_update_id"].clone();
            assert!(uid.is_string(), "round {round}: missing workflow_update_id: {task}");
            let (st, res) = finish_task(
                &app_b,
                &task,
                json!([{"type": "complete_update", "update_id": uid, "result": envelope(Payload::Long(1))}]),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "round {round}: complete_update failed: {res}");
        }

        let events = assert_contiguous_history(&app_a, &workflow_id, &run_id, &format!("round {round}")).await;
        let mut accepted_ids = HashSet::new();
        let mut applied_ids = HashSet::new();
        for event in &events {
            match event["event_type"].as_str() {
                Some("UpdateAccepted") => {
                    let event_update_id = event["payload"]["update_id"].as_str().unwrap().to_owned();
                    assert!(
                        accepted_ids.insert(event_update_id),
                        "round {round}: duplicate UpdateAccepted event"
                    );
                }
                Some("UpdateApplied") => {
                    let event_update_id = event["payload"]["update_id"].as_str().unwrap().to_owned();
                    assert!(
                        applied_ids.insert(event_update_id),
                        "round {round}: duplicate UpdateApplied event"
                    );
                }
                _ => {}
            }
        }
        assert_eq!(accepted_ids.len(), 2, "round {round}: expected 2 UpdateAccepted events");
        assert_eq!(applied_ids, accepted_ids, "round {round}: applied != accepted");

        node_a.close().await;
        node_b.close().await;
        database.remove().await;
    }
}

/// Races `POST /cancel`, `POST /terminate`, `activity-tasks/complete`, and
/// `workflow-tasks/complete` simultaneously across two Server replicas on the
/// same open run. Asserts zero 5xx, strictly contiguous history, and **exactly
/// one** terminal workflow event (closed-run fencing holds under concurrency).
#[tokio::test]
async fn concurrent_cancel_terminate_vs_completion_storm() {
    const TERMINAL: [&str; 5] = [
        "WorkflowCompleted",
        "WorkflowFailed",
        "WorkflowCancelled",
        "WorkflowTerminated",
        "WorkflowContinuedAsNew",
    ];
    for round in 0..6 {
        let database = TestDatabase::new().await;
        let node_a = database.open().await.unwrap();
        let node_b = database.open().await.unwrap();
        let app_a = router(node_a.clone());
        let app_b = router(node_b.clone());

        let workflow_id = format!("race-close-storm-{round}");
        let tok_w = register_with_token(&app_a, "close-wf-worker").await;
        let tok_a = register_with_token(&app_b, "close-act-worker").await;

        let started = start(&app_a, &workflow_id).await;
        let run_id = started["run_id"].as_str().unwrap().to_owned();

        let (st, wf_poll1) = request_protocol(
            &app_a,
            "POST",
            "/api/worker/workflow-tasks/poll",
            json!({"worker_id": "close-wf-worker", "task_queue": "test", "timeout_seconds": 0, "registration_token": tok_w}),
            PROTOCOL,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "round {round}: {wf_poll1}");
        let wf_task = wf_poll1["task"].clone();
        assert!(wf_task.is_object(), "round {round}: expected first workflow task");
        let mut body1 = completion(
            &wf_task,
            json!([
                {"type": "schedule_activity", "activity_type": "act", "task_queue": "test", "arguments": envelope(Payload::Array(vec![]))},
                {"type": "open_signal_wait", "signal_name": "poke"}
            ]),
        );
        body1["lease_owner"] = json!("close-wf-worker");
        body1["registration_token"] = json!(tok_w);
        let (st, res) = request_protocol(
            &app_a,
            "POST",
            &format!("/api/worker/workflow-tasks/{}/complete", wf_task["task_id"].as_str().unwrap()),
            body1,
            PROTOCOL,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "round {round}: {res}");

        let (st, act_poll) = request_protocol(
            &app_b,
            "POST",
            "/api/worker/activity-tasks/poll",
            json!({"worker_id": "close-act-worker", "task_queue": "test", "timeout_seconds": 0, "registration_token": tok_a}),
            PROTOCOL,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "round {round}: {act_poll}");
        let act_task = act_poll["task"].clone();
        assert!(act_task.is_object(), "round {round}: expected activity task");

        let (st, sig) = request(
            &app_a,
            "POST",
            &format!("/api/workflows/{workflow_id}/signal/poke"),
            json!({"input": envelope(Payload::Array(vec![]))}),
        )
        .await;
        assert!(st.is_success(), "round {round}: {sig}");
        let (st, wf_poll2) = request_protocol(
            &app_a,
            "POST",
            "/api/worker/workflow-tasks/poll",
            json!({"worker_id": "close-wf-worker", "task_queue": "test", "timeout_seconds": 0, "registration_token": tok_w}),
            PROTOCOL,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "round {round}: {wf_poll2}");
        let wf_task2 = wf_poll2["task"].clone();
        assert!(wf_task2.is_object(), "round {round}: expected second workflow task");

        let barrier = Arc::new(Barrier::new(4));
        let mut storm = Vec::new();

        {
            let app = app_a.clone();
            let barrier = barrier.clone();
            let t = wf_task2.clone();
            let tok = tok_w.clone();
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let mut body = completion(
                    &t,
                    json!([{"type": "complete_workflow", "result": envelope(Payload::String("done".into()))}]),
                );
                body["lease_owner"] = json!("close-wf-worker");
                body["registration_token"] = json!(tok);
                let path = format!("/api/worker/workflow-tasks/{}/complete", t["task_id"].as_str().unwrap());
                let (st, ans) = request_protocol(&app, "POST", &path, body, PROTOCOL).await;
                ("complete_wf", st, ans)
            }));
        }
        {
            let app = app_b.clone();
            let barrier = barrier.clone();
            let wf = workflow_id.clone();
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let (st, ans) = request(
                    &app,
                    "POST",
                    &format!("/api/workflows/{wf}/terminate"),
                    json!({"reason": "storm-terminate"}),
                )
                .await;
                ("terminate", st, ans)
            }));
        }
        {
            let app = app_a.clone();
            let barrier = barrier.clone();
            let wf = workflow_id.clone();
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let (st, ans) = request(
                    &app,
                    "POST",
                    &format!("/api/workflows/{wf}/cancel"),
                    json!({"reason": "storm-cancel"}),
                )
                .await;
                ("cancel", st, ans)
            }));
        }
        {
            let app = app_b.clone();
            let barrier = barrier.clone();
            let t = act_task.clone();
            let tok = tok_a.clone();
            storm.push(tokio::spawn(async move {
                barrier.wait().await;
                let path = format!("/api/worker/activity-tasks/{}/complete", t["task_id"].as_str().unwrap());
                let (st, ans) = request_protocol(
                    &app,
                    "POST",
                    &path,
                    json!({
                        "lease_owner": "close-act-worker",
                        "activity_attempt_id": t["activity_attempt_id"],
                        "registration_token": tok,
                        "result": envelope(Payload::String("act-ok".into()))
                    }),
                    PROTOCOL,
                )
                .await;
                ("complete_act", st, ans)
            }));
        }

        for handle in storm {
            let (label, st, ans) = handle.await.unwrap();
            assert!(!st.is_server_error(), "round {round} {label}: 5xx {st}: {ans}");
        }

        let events = assert_contiguous_history(&app_a, &workflow_id, &run_id, &format!("round {round}")).await;
        let terminals: Vec<&str> = events
            .iter()
            .filter_map(|e| e["event_type"].as_str())
            .filter(|t| TERMINAL.contains(t))
            .collect();
        assert_eq!(
            terminals.len(),
            1,
            "round {round}: expected exactly 1 terminal event, got {terminals:?}\nevents={events:?}"
        );

        node_a.close().await;
        node_b.close().await;
        database.remove().await;
    }
}
