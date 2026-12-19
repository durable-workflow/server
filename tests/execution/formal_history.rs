//! Server #1958: replays the Lean model's history monotonicity and claim-cut
//! fencing scenarios (`formal/vectors/history-v1.json`) over HTTP on every
//! supported database. Holds the Server to strictly contiguous `1..=N` history
//! sequences, at-most-one terminal event, #1875 signal-behind-selection fencing,
//! and #1811 update-behind-wake fencing.
use super::selections::child_and_signal_selection;
use super::*;

#[derive(serde::Deserialize)]
struct Vectors {
    fixture_schema: String,
    scenarios: Vec<Scenario>,
}

#[derive(serde::Deserialize)]
struct Scenario {
    id: String,
    steps: Vec<Value>,
}

fn is_terminal_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "WorkflowCompleted"
            | "WorkflowFailed"
            | "WorkflowCancelled"
            | "WorkflowTerminated"
            | "WorkflowContinuedAsNew"
            | "WorkflowTimedOut"
    )
}

fn is_abandoned_activity_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "ActivityCompleted" | "ActivityFailed" | "ActivityTimedOut" | "ActivityCancelled"
    )
}

fn assert_history_invariants(history: &Value, context: &str, allow_abandoned_post_cancel: bool) {
    let events = history.as_array().expect("history array");
    assert!(!events.is_empty(), "{context}: empty history");
    let mut terminal_idx: Option<(usize, &str)> = None;
    for (idx, ev) in events.iter().enumerate() {
        let expected_seq = (idx + 1) as i64;
        assert_eq!(
            ev["sequence"].as_i64(),
            Some(expected_seq),
            "{context}: non-contiguous history sequence at index {idx}: {history}"
        );
        let et = ev["event_type"].as_str().unwrap_or("");
        if is_terminal_event(et) {
            assert!(
                terminal_idx.is_none(),
                "{context}: duplicate terminal event {et}: {history}"
            );
            terminal_idx = Some((idx, et));
        } else if let Some((_, term)) = terminal_idx {
            let allowed =
                allow_abandoned_post_cancel && term == "WorkflowCancelled" && is_abandoned_activity_event(et);
            assert!(
                allowed,
                "{context}: unexpected event {et} after terminal {term}: {history}"
            );
        }
    }
}

struct HistoryReplay<'a> {
    database: &'a TestDatabase,
    app: Router,
    wf_id: String,
    run_id: String,
    parent_worker: &'static str,
    child_worker: &'static str,
    initial_task: Option<Value>,
    child_task: Option<Value>,
    signal_claim: Option<Value>,
    update_claim: Option<Value>,
    update_id: Option<Value>,
    activity_task: Option<Value>,
    timer_active: bool,
    allow_abandoned: bool,
}

impl<'a> HistoryReplay<'a> {
    async fn start(database: &'a TestDatabase, app: Router, scenario: &Scenario) -> Self {
        let wf_id = format!("formal-history-{}", scenario.id);
        let parent_worker = "fh-parent";
        let child_worker = "fh-child";
        Self::register_workers(&app, &scenario.id, parent_worker, child_worker).await;

        let started = start(&app, &wf_id).await;
        let run_id = started["run_id"].as_str().unwrap().to_owned();
        let initial_task = Some(Self::poll_initial_task(&app, &scenario.id, parent_worker).await);

        Self {
            database,
            app,
            wf_id,
            run_id,
            parent_worker,
            child_worker,
            initial_task,
            child_task: None,
            signal_claim: None,
            update_claim: None,
            update_id: None,
            activity_task: None,
            timer_active: false,
            allow_abandoned: false,
        }
    }

    async fn register_workers(
        app: &Router,
        scenario_id: &str,
        parent_worker: &str,
        child_worker: &str,
    ) {
        if scenario_id.contains("update") {
            update_worker(app, parent_worker).await;
        } else if scenario_id.contains("cooperatively-cancelled") {
            let (st, reg) = request_protocol(
                app,
                "POST",
                "/api/worker/register",
                json!({
                    "worker_id": parent_worker,
                    "task_queue": "test",
                    "runtime": "rust",
                    "supported_workflow_types": ["echo"],
                    "supported_activity_types": ["act"],
                    "capabilities": ["cooperative_cancellation"]
                }),
                "1.20",
            )
            .await;
            assert!(st.is_success(), "register {parent_worker}: {reg}");
        } else {
            register(app, parent_worker, json!(["echo"]), json!(["act"])).await;
        }
        register(app, child_worker, json!(["selection-child"]), json!([])).await;
    }

    async fn poll_initial_task(app: &Router, scenario_id: &str, parent_worker: &str) -> Value {
        if scenario_id.contains("cooperatively-cancelled") {
            let (st, polled) = request_protocol(
                app,
                "POST",
                "/api/worker/workflow-tasks/poll",
                json!({"worker_id": parent_worker, "task_queue": "test", "timeout_seconds": 0}),
                "1.20",
            )
            .await;
            assert_eq!(st, StatusCode::OK, "{polled}");
            polled["task"].clone()
        } else {
            poll(app, parent_worker, "workflow").await
        }
    }

    async fn op_open_selection(&mut self, expect: &str, ctx: &str) {
        if let Some(task) = self.initial_task.take() {
            let (status, body) = finish_task(&self.app, &task, child_and_signal_selection()).await;
            assert_eq!(expect, "appended", "{ctx}: {body}");
            assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
            self.child_task = Some(poll(&self.app, self.child_worker, "workflow").await);
        } else {
            assert_eq!(expect, "refused", "{ctx}");
        }
    }

    async fn op_receive_signal(&self, expect: &str, ctx: &str) {
        let (status, body) = request(
            &self.app,
            "POST",
            &format!("/api/workflows/{}/signal/first", self.wf_id),
            json!({"input": envelope(Payload::Array(vec![Payload::Long(1)]))}),
        )
        .await;
        if expect == "appended" {
            assert_eq!(status, StatusCode::ACCEPTED, "{ctx}: {body}");
        } else {
            assert!(
                !status.is_success() || body["outcome"] == "rejected_not_active",
                "{ctx}: expected refusal, got {status} {body}"
            );
        }
    }

    async fn op_claim_signal(&mut self, expect: &str, ctx: &str) {
        let task = poll(&self.app, self.parent_worker, "workflow").await;
        if expect == "claimed" {
            assert!(task.is_object(), "{ctx}: expected signal claim");
            self.signal_claim = Some(task);
        } else {
            assert!(!task.is_object(), "{ctx}: expected no claim, got {task}");
        }
    }

    async fn op_claim_update(&mut self, expect: &str, ctx: &str) {
        if let Some(task) = self.initial_task.take() {
            let (status, body) = finish_task(
                &self.app,
                &task,
                json!([{"type":"start_timer","delay_seconds":3600}]),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
            self.timer_active = true;
        }
        if self.update_id.is_none() {
            if !self.submit_update(expect, ctx).await {
                return;
            }
        } else if expect == "claimed" {
            self.drain_resumed_timer_task(ctx).await;
        }
        if self.update_claim.is_none() {
            let task = poll(&self.app, self.parent_worker, "workflow").await;
            if expect == "claimed" {
                assert!(task.is_object(), "{ctx}: expected update claim");
                self.update_claim = Some(task);
            } else {
                assert!(!task.is_object(), "{ctx}: expected refused update claim, got {task}");
            }
        }
    }

    async fn submit_update(&mut self, expect: &str, ctx: &str) -> bool {
        let (status, accepted) = request(
            &self.app,
            "POST",
            &format!("/api/workflows/{}/update/set", self.wf_id),
            json!({
                "input": envelope(Payload::Array(vec![Payload::Long(5)])),
                "wait_for": "accepted"
            }),
        )
        .await;
        if expect == "refused" {
            assert!(
                !status.is_success() || accepted["outcome"] == "rejected_not_active",
                "{ctx}: expected closed update refusal, got {status} {accepted}"
            );
            return false;
        }
        assert_eq!(status, StatusCode::ACCEPTED, "{ctx}: {accepted}");
        self.update_id = Some(accepted["update_id"].clone());
        true
    }

    async fn drain_resumed_timer_task(&mut self, ctx: &str) {
        let maybe = poll(&self.app, self.parent_worker, "workflow").await;
        if maybe["resume_source_kind"] == "timer" {
            let (status, body) = finish_task(
                &self.app,
                &maybe,
                json!([{"type":"open_signal_wait","signal_name":"finish"}]),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
        } else if maybe.is_object() {
            self.update_claim = Some(maybe);
        }
    }

    async fn op_resolve_selection(&mut self, expect: &str, ctx: &str) {
        let child = self.child_task.take().expect("child task");
        let (status, body) = finish_task(
            &self.app,
            &child,
            json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
        let hist = run_history(&self.app, &json!(self.wf_id), &json!(self.run_id)).await;
        let winners: Vec<_> = hist
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["event_type"] == "SelectionResolved")
            .collect();
        assert_eq!(winners.len(), 1, "{ctx}: expected single SelectionResolved: {hist}");
        if expect != "appended" {
            assert_eq!(winners[0]["payload"]["operation_kind"], "signal", "{ctx}: {hist}");
        }
    }

    async fn op_resolve_wait(&self, expect: &str, ctx: &str) {
        if !self.timer_active {
            assert_eq!(expect, "refused", "{ctx}");
            return;
        }
        self.database
            .execute(sqlx::AssertSqlSafe(format!(
                "UPDATE workflow_run_timers SET fire_at='2000-01-01 00:00:00' WHERE workflow_run_id='{}' AND status='pending'",
                self.run_id
            )))
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let hist = run_history(&self.app, &json!(self.wf_id), &json!(self.run_id)).await;
                if hist.as_array().unwrap().iter().any(|e| e["event_type"] == "TimerFired") {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{ctx}: timer did not fire"));
        assert_eq!(expect, "appended", "{ctx}");
    }

    async fn op_complete_signal_claim(&mut self, expect: &str, ctx: &str) {
        let claim = self.signal_claim.take().expect("signal claim");
        let (status, body) = finish_task(
            &self.app,
            &claim,
            json!([{"type":"open_signal_wait","signal_name":"after"}]),
        )
        .await;
        if expect == "fenced_selection_behind_cut" {
            assert_eq!(status, StatusCode::CONFLICT, "{ctx}: {body}");
            assert_eq!(body["reason"], "signal_queued_behind_selection", "{ctx}: {body}");
            assert_eq!(body["recorded"], false, "{ctx}: {body}");
            assert_eq!(body["task_status"], "ready", "{ctx}: {body}");
        } else {
            assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
        }
    }

    async fn op_complete_update_claim(&mut self, expect: &str, ctx: &str) {
        let claim = self.update_claim.take().expect("update claim");
        let uid = self.update_id.as_ref().expect("update id");
        let (status, body) = finish_task(
            &self.app,
            &claim,
            json!([{"type":"complete_update","update_id":uid,"result":envelope(Payload::Long(5))}]),
        )
        .await;
        if expect == "fenced_update_behind_wake" {
            assert_eq!(status, StatusCode::CONFLICT, "{ctx}: {body}");
            assert_eq!(body["reason"], "update_queued_behind_wake", "{ctx}: {body}");
            assert_eq!(body["recorded"], false, "{ctx}: {body}");
            assert_eq!(body["task_status"], "ready", "{ctx}: {body}");
        } else {
            assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
        }
    }

    async fn op_close_cooperatively(&mut self, ctx: &str) {
        self.allow_abandoned = true;
        let task = self.initial_task.take().expect("initial task");
        let (status, body) = request_protocol(
            &self.app,
            "POST",
            &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
            json!({
                "lease_owner": task["lease_owner"],
                "workflow_task_attempt": task["workflow_task_attempt"],
                "commands": [{
                    "type": "schedule_activity",
                    "activity_type": "act",
                    "task_queue": "test",
                    "cancellation_policy": "abandon",
                    "schedule_to_close_timeout": 300,
                    "arguments": envelope(Payload::Array(vec![]))
                }]
            }),
            "1.20",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
        self.activity_task = Some(poll(&self.app, self.parent_worker, "activity").await);

        let (status, req) = request(
            &self.app,
            "POST",
            &format!("/api/workflows/{}/request-cancellation", self.wf_id),
            json!({"reason":"formal history","cleanup_timeout_seconds":60}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{ctx}: {req}");
        let request_id = req["cancellation_request"]["request_id"].clone();

        let (status, polled) = request_protocol(
            &self.app,
            "POST",
            "/api/worker/workflow-tasks/poll",
            json!({"worker_id": self.parent_worker, "task_queue": "test", "timeout_seconds": 0}),
            "1.20",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ctx}: {polled}");
        let cancel_task = polled["task"].clone();
        assert!(cancel_task.is_object(), "{ctx}: expected cancel workflow task");

        let (status, delivered) = request_protocol(
            &self.app,
            "POST",
            &format!(
                "/api/worker/workflow-tasks/{}/deliver-cancellation",
                cancel_task["task_id"].as_str().unwrap()
            ),
            json!({
                "lease_owner": cancel_task["lease_owner"],
                "workflow_task_attempt": cancel_task["workflow_task_attempt"],
                "request_id": request_id,
                "sequence": 1,
                "call_kind": "activity"
            }),
            "1.20",
        )
        .await;
        assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{ctx}: {delivered}");

        let (status, closed) = finish_task(
            &self.app,
            &cancel_task,
            json!([{"type":"complete_workflow","result":envelope(Payload::Null)}]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ctx}: {closed}");
    }

    async fn op_close_run(&mut self, reason: &str, expect: &str, ctx: &str) {
        if expect == "refused" {
            let (status, body) = request(
                &self.app,
                "POST",
                &format!("/api/workflows/{}/terminate", self.wf_id),
                json!({"reason":"late terminate"}),
            )
            .await;
            assert!(!status.is_success(), "{ctx}: expected refusal on closed run, got {status} {body}");
        } else if reason == "cooperatively_cancelled" {
            self.op_close_cooperatively(ctx).await;
        } else {
            let (status, body) = request(
                &self.app,
                "POST",
                &format!("/api/workflows/{}/terminate", self.wf_id),
                json!({"reason":"formal history close"}),
            )
            .await;
            assert!(status.is_success(), "{ctx}: {body}");
            self.initial_task = None;
        }
    }

    async fn op_settle_abandoned_activity(&mut self, expect: &str, ctx: &str) {
        if expect == "refused" {
            assert!(self.activity_task.is_none(), "{ctx}: no abandoned activity in direct-close scenario");
            return;
        }
        let act = self.activity_task.take().expect("abandoned activity task");
        let (status, body) = request(
            &self.app,
            "POST",
            &format!("/api/worker/activity-tasks/{}/complete", act["task_id"].as_str().unwrap()),
            json!({
                "lease_owner": self.parent_worker,
                "activity_attempt_id": act["activity_attempt_id"],
                "result": envelope(Payload::Null)
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
    }

    async fn apply_step(&mut self, scenario_id: &str, idx: usize, step: &Value) {
        let op = step["op"].as_str().unwrap();
        let expect = step["expect"].as_str().unwrap();
        let ctx = format!("{scenario_id} step {idx} ({op})");

        match op {
            "open_selection" => self.op_open_selection(expect, &ctx).await,
            "receive_signal" => self.op_receive_signal(expect, &ctx).await,
            "claim_signal" => self.op_claim_signal(expect, &ctx).await,
            "claim_update" => self.op_claim_update(expect, &ctx).await,
            "resolve_selection" => self.op_resolve_selection(expect, &ctx).await,
            "resolve_wait" => self.op_resolve_wait(expect, &ctx).await,
            "complete_signal_claim" => self.op_complete_signal_claim(expect, &ctx).await,
            "complete_update_claim" => self.op_complete_update_claim(expect, &ctx).await,
            "close_run" => self.op_close_run(step["reason"].as_str().unwrap(), expect, &ctx).await,
            "settle_abandoned_activity" => self.op_settle_abandoned_activity(expect, &ctx).await,
            other => panic!("{ctx}: unknown history vector op {other}"),
        }

        let hist = run_history(&self.app, &json!(self.wf_id), &json!(self.run_id)).await;
        assert_history_invariants(&hist, &ctx, self.allow_abandoned);
    }
}

async fn replay_scenario(database: &TestDatabase, scenario: &Scenario) {
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let mut replay = HistoryReplay::start(database, app, scenario).await;
    for (idx, step) in scenario.steps.iter().enumerate() {
        replay.apply_step(&scenario.id, idx, step).await;
    }
    runtime.close().await;
}

#[tokio::test]
async fn history_monotonicity_and_claim_cut_vectors_hold_on_server() {
    let vectors: Vectors =
        serde_json::from_str(include_str!("../../formal/vectors/history-v1.json")).unwrap();
    assert_eq!(vectors.fixture_schema, "durable-workflow.formal-history/v1");
    assert!(!vectors.scenarios.is_empty());

    let database = TestDatabase::new().await;
    for scenario in &vectors.scenarios {
        replay_scenario(&database, scenario).await;
    }
    database.remove().await;
}
