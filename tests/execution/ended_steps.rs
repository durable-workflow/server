use super::*;
use std::time::Duration;

// Server #2084: a cancellation reaches the workflow whatever way an earlier
// step ended, and whenever it ended. Each case of the table runs one step,
// ends it one way, and cancels the run or the step's scope. The run must take
// the delivery and then close by its own command.

const PROTOCOL: &str = "1.20";
const PREPARED: &str = "prepared_local_activities";
type Check = std::result::Result<(), String>;

/// What is cancelled.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Cancel {
    /// The run, with the step outside any scope.
    Run,
    /// The run, with the step in a scope.
    ScopeByRun,
    /// The step's scope, by the workflow itself.
    Scope,
}

/// When the step ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum When {
    /// Before the request; the workflow went on to a timer.
    Before,
    /// After the request and before the worker asks for the delivery.
    Requested,
    /// Between the scope's preparation and its delivery.
    Prepared,
    /// After the delivery was held for the step.
    Held,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Completed,
    Failed,
    Cancelled,
    Terminated,
    /// The deadline of this name passes.
    TimedOut(&'static str),
    /// The first attempt ends this way and a retry waits. The step is open.
    RetryAfterFailure,
    RetryAfterTimeout,
    /// The child retries, or continues as new, and stays open.
    ChildRetried,
    ChildContinued,
    /// The same, and the child's current run then completes.
    ChildRetriedCompleted,
    ChildContinuedCompleted,
    /// The child continues as new, and that run times out.
    ChildContinuedTimedOut,
    /// Never, as far as the Server can tell: the worker is gone or silent, and
    /// the wait ends for this reason (Server #2095).
    Lost(&'static str),
}

impl End {
    fn open(self) -> bool {
        matches!(self, End::RetryAfterFailure | End::RetryAfterTimeout | End::ChildRetried | End::ChildContinued)
    }
}

macro_rules! ensure {
    ($condition:expr, $($message:tt)*) => { if !$condition { return Err(format!($($message)*)); } };
}

async fn post(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", path, body, PROTOCOL).await
}

async fn call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    post(app, &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body).await
}

async fn poll(app: &Router, queue: &str, kind: &str) -> Value {
    let (status, body) = post(app, &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id": format!("{queue}-worker"), "task_queue": queue, "timeout_seconds": 0})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn claim(app: &Router, queue: &str, kind: &str) -> Value {
    poll(app, queue, kind).await["task"].clone()
}

/// The next task of a kind, waiting up to ten seconds for a deadline.
async fn next(app: &Router, queue: &str, kind: &str) -> std::result::Result<Value, String> {
    let mut last = Value::Null;
    for _ in 0..200 {
        last = poll(app, queue, kind).await;
        if !last["task"].is_null() {
            return Ok(last["task"].clone());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    last.as_object_mut().unwrap().remove("server_capabilities");
    Err(format!("no {kind} task on {queue}: {last}"))
}

async fn finish(app: &Router, task: &Value, commands: Value) -> Check {
    let (status, body) = call(app, task, "complete", json!({"commands": commands})).await;
    ensure!(status == StatusCode::OK, "completion refused: {status} {body}");
    Ok(())
}

/// Keeps the workers live: a cancelled run is given only to a worker heard
/// from in the last 60 seconds.
async fn beat(app: &Router) {
    for worker in ["test-worker", "kids-worker"] {
        let (status, body) = request(app, "POST", "/api/worker/heartbeat", json!({"worker_id": worker})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

struct Case<'a> {
    app: &'a Router,
    database: &'a TestDatabase,
    step: &'static str,
    policy: &'static str,
    end: End,
    cancel: Cancel,
    when: When,
    workflow: String,
    run: Value,
}

impl Case<'_> {
    async fn history(&self) -> Value {
        run_history(self.app, &self.run["workflow_id"], &self.run["run_id"]).await
    }

    fn command(&self) -> Value {
        let empty = envelope(Payload::Array(vec![]));
        match self.step {
            "activity" => {
                let mut command = json!({"type": "schedule_activity", "activity_type": "act", "arguments": empty,
                    "cancellation_policy": self.policy, "start_to_close_timeout": 300, "retry_policy": {"max_attempts": 1}});
                match self.end {
                    End::TimedOut(field) => {
                        command["start_to_close_timeout"] = json!(if field.starts_with("schedule_to_close") { 1 } else { 300 });
                        command[field] = json!(1);
                    }
                    End::Lost(field) if command.get(field).is_some() || field == "heartbeat_timeout" => command[field] = json!(2),
                    End::RetryAfterFailure => command["retry_policy"] = json!({"max_attempts": 3, "backoff_seconds": [600]}),
                    End::RetryAfterTimeout => {
                        command["start_to_close_timeout"] = json!(1);
                        command["retry_policy"] = json!({"max_attempts": 3, "backoff_seconds": [600]});
                    }
                    _ => {}
                }
                command
            }
            "child" => {
                let mut command = json!({"type": "start_child_workflow", "workflow_type": "child", "queue": "kids", "arguments": empty,
                    "cancellation_policy": self.policy});
                match self.end {
                    End::TimedOut(field) => command[field] = json!(2),
                    End::ChildContinuedTimedOut => command["run_timeout_seconds"] = json!(2),
                    End::ChildRetried | End::ChildRetriedCompleted =>
                        command["retry_policy"] = json!({"max_attempts": 2, "backoff_seconds": [0]}),
                    _ => {}
                }
                command
            }
            "timer" => json!({"type": "start_timer", "delay_seconds": 1}),
            "signal" => json!({"type": "open_signal_wait", "signal_name": "go",
                "timeout_seconds": if matches!(self.end, End::TimedOut(_)) { 1 } else { 600 }}),
            _ => json!({"type": "open_condition_wait", "condition_key": "ready",
                "timeout_seconds": if matches!(self.end, End::TimedOut(_)) { 1 } else { 600 }}),
        }
    }

    fn call_kind(&self) -> &'static str {
        if self.step == "local" { "local_activity" } else { self.step }
    }

    /// Ends the step. `leased` is the activity attempt, the child's task or
    /// the local attempt with its claim.
    async fn end(&self, leased: &Value) -> Check {
        let app = self.app;
        let kind = |event: &'static str| async move {
            for _ in 0..200 {
                if self.history().await.as_array().unwrap().iter().any(|recorded| recorded["event_type"] == event) {
                    return Ok(());
                }
                // A poll applies the deadlines that have passed.
                claim(app, "none", "activity").await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(format!("no {event}"))
        };
        match (self.step, self.end) {
            (_, End::Lost("lease_expired")) => {
                let past = "2020-01-02 03:04:05.000000";
                self.database.execute(sqlx::AssertSqlSafe(format!("UPDATE activity_attempts SET lease_expires_at='{past}' WHERE lease_expires_at IS NOT NULL"))).await;
                self.database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_runs SET cancellation_scope_recovery_until='{past}' WHERE cancellation_scope_recovery_until IS NOT NULL"))).await;
                Ok(())
            }
            (_, End::Lost(_)) => Ok(()),
            ("activity", End::TimedOut(_)) => kind("ActivityTimedOut").await,
            ("activity", End::RetryAfterTimeout) => kind("ActivityRetryScheduled").await,
            ("activity", _) => {
                let (route, extra) = if self.end == End::Completed {
                    ("complete", json!({"result": envelope(Payload::Long(1))}))
                } else {
                    ("fail", json!({"failure": {"type": "Boom", "message": "failed", "non_retryable": self.end == End::Failed}}))
                };
                let mut body = json!({"activity_attempt_id": leased["activity_attempt_id"], "lease_owner": leased["lease_owner"]});
                body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                let (status, body) = post(app, &format!("/api/worker/activity-tasks/{}/{route}", leased["task_id"].as_str().unwrap()), body).await;
                ensure!(status == StatusCode::OK, "activity {route}: {status} {body}");
                Ok(())
            }
            ("local", _) => {
                let report = match self.end {
                    End::Completed => json!({"outcome": "completed", "result": envelope(Payload::Long(1))}),
                    End::TimedOut(_) => {
                        tokio::time::sleep(Duration::from_millis(1100)).await;
                        json!({"outcome": "failed", "message": "too slow", "exception_type": "Boom", "non_retryable": true})
                    }
                    _ => json!({"outcome": "failed", "message": "failed", "exception_type": "Boom", "non_retryable": true}),
                };
                let (status, body) = call(app, &leased["claim"], &format!("local-activities/{}/outcome",
                    leased["activity_attempt_id"].as_str().unwrap()), json!({"report": report})).await;
                // After the request the attempt is fenced: the worker drops its
                // result and delivers the cancellation at this step.
                let fenced = self.when != When::Before && status == StatusCode::CONFLICT && body["reason"] == "cancellation_requested";
                // The Server ended it at its deadline by itself.
                let late = matches!(self.end, End::TimedOut(_)) && status == StatusCode::CONFLICT && body["reason"] == "stale_activity_attempt";
                ensure!(status == StatusCode::OK || fenced || late, "local outcome: {status} {body}");
                Ok(())
            }
            ("child", end) => {
                let done = || json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}]);
                match end {
                    End::Completed => finish(app, leased, done()).await,
                    End::Cancelled | End::Terminated => {
                        let route = if end == End::Cancelled { "cancel" } else { "terminate" };
                        let (status, body) = request(app, "POST", &format!("/api/workflows/{}/{route}", leased["workflow_id"].as_str().unwrap()), json!({})).await;
                        ensure!(status.is_success(), "{route}: {status} {body}");
                        if end == End::Cancelled {
                            end_cleanup_time(app, self.database, &body).await;
                        }
                        Ok(())
                    }
                    End::Failed => finish(app, leased, json!([{"type": "fail_workflow", "message": "failed", "exception_type": "Boom", "exception_class": "Boom", "non_retryable": true}])).await,
                    End::TimedOut(_) => self.expire(leased).await,
                    _ => {
                        let first = if matches!(end, End::ChildRetried | End::ChildRetriedCompleted) {
                            json!([{"type": "fail_workflow", "message": "failed", "exception_type": "Boom", "exception_class": "Boom", "non_retryable": false}])
                        } else {
                            json!([{"type": "continue_as_new"}])
                        };
                        finish(app, leased, first).await?;
                        match end {
                            End::ChildRetriedCompleted | End::ChildContinuedCompleted => finish(app, &next(app, "kids", "workflow").await?, done()).await,
                            End::ChildContinuedTimedOut => self.expire(&next(app, "kids", "workflow").await?).await,
                            _ => Ok(()),
                        }
                    }
                }
            }
            ("timer", _) => kind("TimerFired").await,
            (_, End::TimedOut(_)) => kind("TimerFired").await,
            _ => {
                let (status, body) = request(app, "POST", &format!("/api/workflows/{}/signal/go", self.workflow), json!({"input": envelope(Payload::Array(vec![]))})).await;
                ensure!(status == StatusCode::ACCEPTED, "signal: {status} {body}");
                Ok(())
            }
        }
    }

    /// Lets the child's run deadline pass; its next answer closes it.
    async fn expire(&self, leased: &Value) -> Check {
        tokio::time::sleep(Duration::from_millis(2300)).await;
        let (status, body) = call(self.app, leased, "complete", json!({"commands": [{"type": "complete_workflow", "result": envelope(Payload::Long(1))}]})).await;
        ensure!(status == StatusCode::CONFLICT, "the child outlived its deadline: {status} {body}");
        Ok(())
    }

    async fn request_run(&self) -> Check {
        let (status, body) = request(self.app, "POST", &format!("/api/workflows/{}/cancel", self.workflow), json!({"cleanup_timeout_seconds": self.cleanup_seconds()})).await;
        ensure!(status == StatusCode::ACCEPTED, "request: {status} {body}");
        Ok(())
    }

    fn cleanup_seconds(&self) -> i64 {
        match (self.end, self.cancel) {
            // The run waits for half of it, and the scope for all of it.
            (End::Lost("wait_limit"), Cancel::Scope) => 3,
            (End::Lost("wait_limit"), _) => 6,
            _ => 300,
        }
    }

    /// The wait has ended without a word from the worker. History says why, and
    /// what the worker says now changes nothing.
    async fn check_lost(&self, leased: &Value, why: &str) -> Check {
        let stops = |history: &Value| history.as_array().unwrap().iter().filter(|event| event["event_type"] == "ActivityCancellationAcknowledged")
            .map(|event| event["payload"]["evidence_source"].clone()).collect::<Vec<_>>();
        let before = self.history().await;
        if self.step == "child" {
            ensure!(!kinds(&before).contains("ChildRunC") && !has(&before, "ChildCancellationResolved"), "the child has ended: {}", kinds(&before));
            return Ok(());
        }
        ensure!(stops(&before) == [json!(why)], "stops {:?}", stops(&before));
        let path = |route: &str| format!("/api/worker/activity-tasks/{}/{route}", leased["task_id"].as_str().unwrap());
        let late = json!({"activity_attempt_id": leased["activity_attempt_id"], "lease_owner": leased["lease_owner"]});
        let mut result = late.clone();
        result["result"] = envelope(Payload::Long(1));
        let (status, body) = post(self.app, &path("complete"), result).await;
        ensure!(status == StatusCode::CONFLICT && body["reason"] == "stale_attempt", "late result: {status} {body}");
        let mut stopped = late.clone();
        stopped["request_id"] = self.request_id(if self.cancel == Cancel::Run { REQUEST } else { "CancellationScopeRequested" }).await?;
        let (status, body) = post(self.app, &path("acknowledge-cancellation"), stopped).await;
        ensure!(status == StatusCode::OK && body["duplicate"] == true, "late confirmation: {status} {body}");
        let (status, body) = post(self.app, &path("heartbeat"), late).await;
        ensure!(status == StatusCode::OK && body["cancel_requested"] == true, "late heartbeat: {status} {body}");
        ensure!(self.history().await == before, "a late answer changed the history");
        Ok(())
    }

    async fn check(&self) -> Check {
        let app = self.app;
        let mut task = next(app, "test", "workflow").await?;
        let scope = if self.cancel == Cancel::Run {
            None
        } else {
            let (status, body) = call(app, &task, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
            ensure!(status == StatusCode::OK, "open: {body}");
            Some(body["scope_id"].clone())
        };
        let step = if scope.is_some() { 2 } else { 1 };
        let scoped = |mut command: Value| {
            if let Some(scope) = &scope {
                command["cancellation_scope_id"] = scope.clone();
            }
            command
        };
        let stop = scope.iter().filter(|_| self.cancel == Cancel::Scope)
            .map(|scope| json!({"type": "request_scope_cancellation", "scope_id": scope, "reason": "stop", "cleanup_timeout_seconds": self.cleanup_seconds()})).collect::<Vec<_>>();
        let timer = scoped(json!({"type": "start_timer", "delay_seconds": 600}));

        // The step starts, and what will end it is leased.
        let mut leased = Value::Null;
        if self.step == "local" {
            let mut descriptor = json!({"type": "record_local_activity", "activity_type": "act", "arguments": envelope(Payload::Long(3)),
                "cancellation_policy": self.policy, "start_to_close_timeout": 60});
            if let End::TimedOut(field) = self.end {
                descriptor[format!("{field}_timeout")] = json!(1);
                if field == "schedule_to_close" {
                    descriptor["start_to_close_timeout"] = json!(1);
                }
            }
            if let Some(scope) = &scope {
                descriptor["cancellation_scope_id"] = scope.clone();
            }
            let (status, body) = call(app, &task, "local-activities/prepare", json!({"sequence": step, "worker_attempt_id": "w-1", "descriptor": descriptor})).await;
            ensure!(status == StatusCode::OK, "local prepare: {status} {body}");
            leased = json!({"activity_attempt_id": body["activity_attempt_id"], "claim": task});
        } else {
            let mut commands = vec![scoped(self.command())];
            if self.when != When::Before {
                commands.extend(stop.clone());
            }
            finish(app, &task, json!(commands)).await?;
            match (self.step, self.end) {
                ("activity", End::TimedOut("schedule_to_start_timeout" | "schedule_to_close_timeout")) => {}
                ("activity", _) => leased = next(app, "test", "activity").await?,
                ("child", _) => leased = next(app, "kids", "workflow").await?,
                _ => {}
            }
        }

        // The request, and the step's end before or after it.
        let sequence = if self.when == When::Before {
            self.end(&leased).await?;
            if self.step != "local" {
                task = next(app, "test", "workflow").await?;
            }
            let mut commands = vec![timer];
            commands.extend(stop);
            finish(app, &task, json!(commands)).await?;
            if self.cancel != Cancel::Scope {
                self.request_run().await?;
            }
            step + 1
        } else {
            if self.cancel != Cancel::Scope {
                self.request_run().await?;
            }
            if self.when == When::Requested {
                self.end(&leased).await?;
            }
            step
        };
        let kind = if self.when == When::Before { "timer" } else { self.call_kind() };
        if self.step != "local" || self.when == When::Before {
            task = next(app, "test", "workflow").await?;
        }

        // The delivery.
        let mut delivered = Value::Null;
        for turn in 0..2 {
            if self.cancel == Cancel::Run {
                let at = json!({"request_id": self.request_id("CooperativeCancellationRequested").await?, "sequence": sequence, "call_kind": kind});
                delivered = call(app, &task, "deliver-cancellation", at).await.1;
            } else {
                let at = json!({"scope_id": scope, "request_id": self.request_id("CancellationScopeRequested").await?, "sequence": sequence, "call_kind": kind});
                let (status, prepared) = call(app, &task, "cancellation-scopes/prepare", at.clone()).await;
                ensure!(status == StatusCode::OK && prepared["prepared"] == true, "prepare: {status} {prepared}");
                if self.when == When::Prepared && turn == 0 {
                    self.end(&leased).await?;
                }
                delivered = call(app, &task, "cancellation-scopes/deliver", at).await.1;
            }
            if delivered["delivered"] == true || turn == 1 {
                break;
            }
            // The worker says that its callback has stopped, and asks again.
            if self.step == "local" && self.policy == "wait_cancellation_completed" {
                let request = self.request_id(if self.cancel == Cancel::Run { REQUEST } else { "CancellationScopeRequested" }).await?;
                let (status, body) = call(app, &task, &format!("local-activities/{}/acknowledge-cancellation", leased["activity_attempt_id"].as_str().unwrap()),
                    json!({"request_id": request})).await;
                ensure!(status == StatusCode::OK, "acknowledge: {status} {body} after {delivered}");
                if delivered["claim_released"] == true {
                    task = next(app, "test", "workflow").await?;
                }
                continue;
            }
            // A held delivery waits until the step ends, and is asked again.
            if self.when != When::Held && !self.end.open() {
                break;
            }
            if delivered["claim_released"] != true {
                let (status, body) = call(app, &task, "fail", json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting"}})).await;
                ensure!(status == StatusCode::OK, "wait: {status} {body} after {delivered}");
            }
            if self.when == When::Held {
                self.end(&leased).await?;
            }
            if self.when != When::Held || self.end == End::ChildContinued {
                // The step is still open: it ends as its request asks.
                let (queue, kind) = if self.step == "child" { ("kids", "workflow") } else { return Err(format!("held for an open {}: {delivered}", self.step)); };
                finish(app, &next(app, queue, kind).await?, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await?;
            }
            // The end of a scope's own wait is found by the repair pass, which
            // doesn't run by itself here.
            for _ in 0..50 {
                if !matches!(self.end, End::Lost(_)) || self.cancel != Cancel::Scope {
                    break;
                }
                let (status, passed) = request(app, "POST", "/api/system/repair/pass", json!({})).await;
                ensure!(status == StatusCode::OK, "repair pass: {status} {passed}");
                if passed["deadline_expired_tasks_created"] != 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            task = next(app, "test", "workflow").await.map_err(|error| format!("{error} after {delivered}"))?;
        }
        ensure!(delivered["delivered"] == true, "not delivered: {}", delivered["reason"]);
        if let End::Lost(why) = self.end {
            self.check_lost(&leased, why).await?;
        }

        // The cleanup goes on, and the workflow ends its own run.
        let (status, body) = call(app, &task, "complete", json!({"commands": [{"type": "complete_workflow", "result": envelope(Payload::Long(1))}]})).await;
        ensure!(status == StatusCode::OK, "close: {status} {body}");
        if !["completed", "cancelled"].contains(&body["run_status"].as_str().unwrap_or_default()) {
            // A signal that arrived meanwhile has its own turn first.
            finish(app, &next(app, "test", "workflow").await?, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await?;
        }
        let history = self.history().await;
        ensure!(history.as_array().unwrap().iter().any(|event| ["WorkflowCompleted", "WorkflowCancelled"].contains(&event["event_type"].as_str().unwrap())), "open: {}", kinds(&history));
        Ok(())
    }

    async fn request_id(&self, kind: &str) -> std::result::Result<Value, String> {
        let history = self.history().await;
        history.as_array().unwrap().iter().find(|event| event["event_type"] == kind)
            .map(|event| if kind == "CancellationScopeRequested" { event["payload"]["request_id"].clone() } else { event["payload"]["cancellation"]["request_id"].clone() })
            .ok_or_else(|| format!("no {kind}: {}", kinds(&history)))
    }
}

fn kinds(history: &Value) -> String {
    history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap()).collect::<Vec<_>>().join(" ")
}

/// Runs a step's rows under every way to cancel and every moment.
async fn table(step: &'static str, policies: &[&'static str], ends: &[End], moments: &[When]) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for (worker, queue, workflows) in [("test-worker", "test", json!(["echo"])), ("kids-worker", "kids", json!(["child"])), ("none-worker", "none", json!([]))] {
        let (status, body) = post(&app, "/api/worker/register", json!({"worker_id": worker, "task_queue": queue, "runtime": "php",
            "supported_workflow_types": workflows, "supported_activity_types": ["act"], "capabilities": ["cooperative_cancellation", PREPARED, "prepared_local_activity_cancellation_policies"]})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let mut failures = Vec::new();
    let mut cases = 0;
    for &policy in policies {
        for &end in ends {
            for cancel in [Cancel::Run, Cancel::ScopeByRun, Cancel::Scope] {
                for &when in moments {
                    let skipped = when == When::Prepared && cancel == Cancel::Run
                        || when == When::Before && end.open()
                        || when == When::Held && policy != "wait_cancellation_completed"
                        // A child that holds a request isn't retried.
                        || when == When::Held && end == End::ChildRetriedCompleted
                        // It has the cleanup time of its scope, and then ends.
                        || step == "child" && matches!(end, End::Lost(_)) && cancel == Cancel::Scope
                        // Server #2089: a stop is awaited although the attempt
                        // has ended and only its retry is left.
                        || when != When::Held && policy == "wait_cancellation_completed"
                            && (end == End::RetryAfterTimeout || end == End::RetryAfterFailure && cancel == Cancel::Run)
                        // A local activity runs inside the claim that would
                        // request its scope's cancellation.
                        || step == "local" && cancel == Cancel::Scope && when != When::Before;
                    if skipped {
                        continue;
                    }
                    cases += 1;
                    beat(&app).await;
                    let workflow = format!("{step}-{cases}");
                    let run = start(&app, &workflow).await;
                    let began = std::time::Instant::now();
                    let case = Case { app: &app, database: &database, step, policy, end, cancel, when, workflow, run };
                    let result = case.check().await;
                    eprintln!("{step} {policy} {end:?} {cancel:?} {when:?}: {:.1}s {}", began.elapsed().as_secs_f32(), result.as_ref().err().map_or("ok", String::as_str));
                    if let Err(error) = result {
                        let history = case.history().await;
                        eprintln!("  {}", kinds(&history));
                        failures.push(format!("{step} {policy} {end:?}, cancelled {cancel:?}, ended {when:?}: {error}\n      {}", kinds(&history)));
                        // Whatever is left must not reach the next case.
                        let _ = request(&app, "POST", &format!("/api/workflows/{}/terminate", case.workflow), json!({})).await;
                    }
                    // Neither may a child that outlived its parent.
                    for started in case.history().await.as_array().unwrap().iter().filter(|event| event["event_type"] == "ChildWorkflowScheduled") {
                        let child = started["payload"]["child_workflow_instance_id"].as_str().unwrap();
                        let _ = request(&app, "POST", &format!("/api/workflows/{child}/terminate"), json!({})).await;
                    }
                    for queue in ["test", "kids"] {
                        for kind in ["workflow", "activity"] {
                            for _ in 0..5 {
                                if claim(&app, queue, kind).await.is_null() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    runtime.close().await;
    database.remove().await;
    assert!(failures.is_empty(), "{} of {cases} cases failed:\n  {}", failures.len(), failures.join("\n  "));
}

/// Server #2095: whatever happens to the worker of a step that has to stop
/// first, the workflow gets its cancellation while it can still clean up.
#[tokio::test]
async fn a_lost_or_silent_worker_does_not_take_the_cleanup() {
    table("activity", &["wait_cancellation_completed"], &[End::Lost("lease_expired"), End::Lost("heartbeat_timeout"), End::Lost("start_to_close_timeout"), End::Lost("wait_limit")],
        &[When::Held]).await;
}

#[tokio::test]
async fn a_child_that_does_not_end_does_not_take_the_cleanup() {
    table("child", &["wait_cancellation_completed"], &[End::Lost("wait_limit")], &[When::Held]).await;
}

const POLICIES: [&str; 2] = ["try_cancel", "wait_cancellation_completed"];

#[tokio::test]
async fn a_cancellation_arrives_after_every_end_of_an_activity() {
    table("activity", &POLICIES, &[End::Completed, End::Failed, End::TimedOut("start_to_close_timeout"), End::TimedOut("schedule_to_start_timeout"),
        End::TimedOut("schedule_to_close_timeout"), End::TimedOut("heartbeat_timeout"), End::RetryAfterFailure, End::RetryAfterTimeout],
        &[When::Before, When::Requested, When::Prepared]).await;
}

#[tokio::test]
async fn a_cancellation_arrives_after_every_end_of_a_child() {
    table("child", &POLICIES, &[End::Completed, End::Failed, End::Cancelled, End::Terminated, End::TimedOut("run_timeout_seconds"), End::TimedOut("execution_timeout_seconds")],
        &[When::Before, When::Requested, When::Prepared, When::Held]).await;
}

#[tokio::test]
async fn a_cancellation_arrives_after_a_child_moved_to_another_run() {
    table("child", &POLICIES, &[End::ChildRetried, End::ChildContinued, End::ChildRetriedCompleted, End::ChildContinuedCompleted, End::ChildContinuedTimedOut],
        &[When::Before, When::Requested, When::Prepared, When::Held]).await;
}

#[tokio::test]
async fn a_cancellation_arrives_after_every_end_of_a_wait() {
    let moments = [When::Before, When::Requested, When::Prepared];
    table("timer", &["none"], &[End::Completed], &moments).await;
    table("signal", &["none"], &[End::Completed, End::TimedOut("wait")], &moments).await;
    table("condition", &["none"], &[End::Completed, End::TimedOut("wait")], &moments).await;
}

#[tokio::test]
async fn a_cancellation_arrives_after_every_end_of_a_local_activity() {
    table("local", &POLICIES, &[End::Completed, End::Failed, End::TimedOut("start_to_close"), End::TimedOut("schedule_to_close"), End::TimedOut("heartbeat")],
        &[When::Before, When::Requested, When::Prepared]).await;
}

const REQUEST: &str = "CooperativeCancellationRequested";

fn has(history: &Value, kind: &str) -> bool {
    history.as_array().unwrap().iter().any(|event| event["event_type"] == kind)
}

/// Every page of a run's history.
async fn whole_history(app: &Router, workflow: &Value, run: &Value) -> Value {
    let base = format!("/api/workflows/{}/runs/{}/history", workflow.as_str().unwrap(), run.as_str().unwrap());
    let (mut events, mut path) = (Vec::new(), base.clone());
    loop {
        let (status, page) = request(app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        events.extend(page["events"].as_array().unwrap().iter().cloned());
        let Some(token) = page["next_page_token"].as_str().filter(|token| !token.is_empty()) else { return Value::Array(events) };
        path = format!("{base}?next_page_token={token}");
    }
}

async fn workers(app: &Router) {
    for (worker, queue, workflows) in [("test-worker", "test", json!(["echo"])), ("kids-worker", "kids", json!(["child", "other-child"]))] {
        let (status, body) = post(app, "/api/worker/register", json!({"worker_id": worker, "task_queue": queue, "runtime": "php",
            "supported_workflow_types": workflows, "supported_activity_types": ["clean"], "capabilities": ["cooperative_cancellation"]})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
}

async fn request_cancellation(app: &Router, path: &str) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/workflows/{path}/cancel"), json!({"cleanup_timeout_seconds": 300})).await
}

fn waiting() -> Value {
    json!([{"type": "start_timer", "delay_seconds": 600}])
}

/// The worker takes the delivery at the timer it waits for, runs one cleanup
/// activity and closes the run.
async fn clean_up(app: &Router, queue: &str) -> String {
    let task = next(app, queue, "workflow").await.unwrap();
    let request = task["cancellation_request"]["request_id"].clone();
    assert!(request.is_string(), "the run has a request: {task}");
    let (_, delivered) = call(app, &task, "deliver-cancellation", json!({"request_id": request, "sequence": 1, "call_kind": "timer"})).await;
    assert_eq!(delivered["delivered"], true, "{delivered}");
    finish(app, &task, json!([{"type": "schedule_activity", "activity_type": "clean", "arguments": envelope(Payload::Array(vec![])),
        "retry_policy": {"max_attempts": 2, "backoff_seconds": [0]}}])).await.unwrap();
    // The cleanup's own activity is retried as usual.
    for (route, extra) in [("fail", json!({"failure": {"type": "Boom", "message": "failed", "non_retryable": false}})), ("complete", json!({"result": envelope(Payload::Long(1))}))] {
        let activity = next(app, queue, "activity").await.unwrap();
        let mut body = json!({"activity_attempt_id": activity["activity_attempt_id"], "lease_owner": activity["lease_owner"]});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let (status, body) = post(app, &format!("/api/worker/activity-tasks/{}/{route}", activity["task_id"].as_str().unwrap()), body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let task = next(app, queue, "workflow").await.unwrap();
    finish(app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await.unwrap();
    task["run_id"].as_str().unwrap().to_owned()
}

// Server #2088: the link between a run and its continuation is no child link.
#[tokio::test]
async fn a_run_that_continued_as_new_is_cancelled_with_its_cleanup() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let first = start(&app, "chain").await;
    for _ in 0..3 {
        finish(&app, &next(&app, "test", "workflow").await.unwrap(), json!([{"type": "continue_as_new"}])).await.unwrap();
    }
    finish(&app, &next(&app, "test", "workflow").await.unwrap(), waiting()).await.unwrap();
    let (status, body) = request_cancellation(&app, "chain").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_ne!(body["run_id"], first["run_id"]);
    assert_eq!(clean_up(&app, "test").await, body["run_id"]);
    let history = run_history(&app, &json!("chain"), &body["run_id"]).await;
    assert!(has(&history, "ActivityCompleted") && has(&history, "WorkflowCancelled"), "{}", kinds(&history));
    runtime.close().await;
    database.remove().await;
}

// The cancellation is requested while a worker runs a task that ends in
// continue-as-new. The workflow hasn't seen it, so the run moves on and takes
// the request along, whether or not the task carried it.
#[tokio::test]
async fn a_request_the_workflow_has_not_seen_moves_to_the_continued_run() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let run = start(&app, "race").await;
    let task = next(&app, "test", "workflow").await.unwrap();
    let (status, asked) = request_cancellation(&app, "race").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{asked}");
    let mut runs = vec![run["run_id"].clone()];
    let mut task = task;
    for carried in [false, true, true] {
        assert_eq!(task["cancellation_request"].is_object(), carried, "{task}");
        finish(&app, &task, json!([{"type": "continue_as_new"}])).await.unwrap();
        task = next(&app, "test", "workflow").await.unwrap();
        runs.push(task["run_id"].clone());
    }
    let last = runs.last().unwrap().clone();
    let history = run_history(&app, &json!("race"), &last).await;
    let taken = history.as_array().unwrap().iter().find(|event| event["event_type"] == REQUEST).unwrap()["payload"]["cancellation"].clone();
    assert_eq!((&taken["root_request_id"], &taken["cleanup_deadline_at"]),
        (&asked["cancellation_request"]["request_id"], &asked["cancellation_request"]["cleanup_deadline_at"]), "{taken}");
    assert_eq!(taken["lineage"].as_array().unwrap().iter().map(|entry| entry["workflow_run_id"].clone()).collect::<Vec<_>>(), runs);

    // The caller asked to cancel the first run. Its history has the request
    // and then names the run it continued as, and so on to the last one.
    let mut found = vec![runs[0].clone()];
    while found.len() < runs.len() {
        let history = run_history(&app, &json!("race"), found.last().unwrap()).await;
        assert!(has(&history, REQUEST), "{}", kinds(&history));
        let continued = history.as_array().unwrap().iter().find(|event| event["event_type"] == "WorkflowContinuedAsNew").unwrap()["payload"].clone();
        found.push(continued["continued_to_run_id"].clone());
    }
    assert_eq!(found, runs);
    // Asking again returns the current run's request and its first deadline.
    // Naming the first run is refused: it isn't the current one.
    let (status, again) = request_cancellation(&app, "race").await;
    assert_eq!((status, &again["duplicate"], &again["run_id"], &again["cancellation_request"]["request_id"], &again["cancellation_request"]["cleanup_deadline_at"]),
        (StatusCode::OK, &json!(true), &last, &taken["request_id"], &taken["cleanup_deadline_at"]), "{again}");
    let (status, refused) = request_cancellation(&app, &format!("race/runs/{}", runs[0].as_str().unwrap())).await;
    assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("selected_run_not_current")), "{refused}");
    assert_eq!(refused["message"], "The workflow goes on in a later run.");
    // The debug view of either run shows the whole chain.
    for run in [&runs[0], &last] {
        let (_, debug) = request(&app, "GET", &format!("/api/workflows/race/runs/{}/debug", run.as_str().unwrap()), Value::Null).await;
        let chain = debug["cancellation_cascade"]["runs"].as_array().unwrap().iter().map(|seen| seen["run_id"].clone()).collect::<Vec<_>>();
        assert_eq!(chain, runs);
    }
    finish(&app, &task, waiting()).await.unwrap();
    assert_eq!(clean_up(&app, "test").await, *runs.last().unwrap());
    let history = run_history(&app, &json!("race"), runs.last().unwrap()).await;
    assert!(has(&history, "ActivityCompleted") && has(&history, "WorkflowCancelled"), "{}", kinds(&history));

    // Once it is delivered, only the cleanup is left: a run that continues as
    // new ends it, and starts no other run.
    start(&app, "seen").await;
    finish(&app, &next(&app, "test", "workflow").await.unwrap(), waiting()).await.unwrap();
    assert_eq!(request_cancellation(&app, "seen").await.0, StatusCode::ACCEPTED);
    let task = next(&app, "test", "workflow").await.unwrap();
    let (_, delivered) = call(&app, &task, "deliver-cancellation",
        json!({"request_id": task["cancellation_request"]["request_id"], "sequence": 1, "call_kind": "timer"})).await;
    assert_eq!(delivered["delivered"], true, "{delivered}");
    let (status, body) = call(&app, &task, "complete", json!({"commands": [{"type": "continue_as_new"}]})).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("cancelled")), "{body}");
    let (_, seen) = request(&app, "GET", "/api/workflows/seen", Value::Null).await;
    assert_eq!((&seen["run_id"], &seen["status"]), (&task["run_id"], &json!("cancelled")), "it starts no new run: {seen}");
    let closed = run_history(&app, &json!("seen"), &task["run_id"]).await.as_array().unwrap().last().unwrap().clone();
    assert_eq!((&closed["event_type"], closed["payload"]["message"].as_str().unwrap().contains("A cancelled workflow can't continue as new.")),
        (&json!("WorkflowCancelled"), true), "{closed}");

    // The other order: the request goes to the run that is current now, and
    // a request that names the earlier run is refused.
    let run = start(&app, "late").await;
    finish(&app, &next(&app, "test", "workflow").await.unwrap(), json!([{"type": "continue_as_new"}])).await.unwrap();
    let (status, body) = request(&app, "POST", &format!("/api/workflows/late/runs/{}/cancel", run["run_id"].as_str().unwrap()), json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = request_cancellation(&app, "late").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_ne!(body["run_id"], run["run_id"]);
    let task = next(&app, "test", "workflow").await.unwrap();
    assert_eq!((&task["run_id"], task["cancellation_request"].is_object()), (&body["run_id"], true), "{task}");
    runtime.close().await;
    database.remove().await;
}

// A workflow that never waits can't see the request, however often it
// continues. The first deadline still ends it.
#[tokio::test]
async fn a_loop_without_any_wait_ends_at_the_cleanup_deadline() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    start(&app, "loop").await;
    let mut task = next(&app, "test", "workflow").await.unwrap();
    let (status, body) = request(&app, "POST", "/api/workflows/loop/cancel", json!({"cleanup_timeout_seconds": 2})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let mut runs = 0;
    let mut last = task["run_id"].clone();
    while !task.is_null() {
        last = task["run_id"].clone();
        let (status, body) = call(&app, &task, "complete", json!({"commands": [{"type": "continue_as_new"}]})).await;
        if status != StatusCode::OK {
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            break;
        }
        runs += 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
        task = claim(&app, "test", "workflow").await;
        if !task.is_null() {
            last = task["run_id"].clone();
        }
    }
    assert!(runs > 3, "{runs}");
    for _ in 0..200 {
        claim(&app, "test", "activity").await;
        let open = task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_runs WHERE status IN ('pending','running','waiting')").await;
        if open == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_runs WHERE status IN ('pending','running','waiting')").await, 0);
    let (_, current) = request(&app, "GET", "/api/workflows/loop", Value::Null).await;
    let history = run_history(&app, &json!("loop"), &current["run_id"]).await;
    let closed = &history.as_array().unwrap().last().unwrap();
    assert_eq!((&closed["event_type"], &closed["payload"]["cancellation_cleanup"]["outcome"]), (&json!("WorkflowCancelled"), &json!("deadline_expired")),
        "after {runs} runs, last claimed {last}: {}", kinds(&history));
    runtime.close().await;
    database.remove().await;
}

/// Moves a child to its next run: it continues as new, continues as another
/// type, or fails and is retried.
async fn move_child(app: &Router, how: char) -> std::result::Result<String, String> {
    let task = next(app, "kids", "workflow").await?;
    finish(app, &task, match how {
        'c' => json!([{"type": "continue_as_new"}]),
        't' => json!([{"type": "continue_as_new", "workflow_type": "other-child"}]),
        _ => json!([{"type": "fail_workflow", "message": "failed", "exception_type": "Boom", "exception_class": "Boom", "non_retryable": false}]),
    }).await?;
    Ok(task["run_id"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn a_cancellation_reaches_the_current_run_of_a_child_that_moved() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let mut failures = Vec::new();
    let long = "c".repeat(120);
    for (number, (before, after)) in [("c", ""), ("", "c"), ("ccc", ""), ("cc", "cc"), ("", "ccc"), ("t", "c"), ("r", "c"), ("c", "r"), ("rc", "rc"), ("cr", "cr"), (long.as_str(), "")].into_iter().enumerate() {
        for policy in POLICIES {
            for scoped in [false, true] {
                let case = format!("{number} before {} {before:.6} after {after} {policy} scoped {scoped}", before.len());
                if let Err(error) = moved(&app, &format!("moved-{number}-{policy}-{scoped}"), before, after, policy, scoped).await {
                    failures.push(format!("{case}: {error}"));
                    for queue in ["test", "kids"] {
                        for _ in 0..3 {
                            claim(&app, queue, "workflow").await;
                        }
                    }
                }
            }
        }
    }
    runtime.close().await;
    database.remove().await;
    assert!(failures.is_empty(), "{} failed:\n  {}", failures.len(), failures.join("\n  "));
}

async fn moved(app: &Router, workflow: &str, before: &str, after: &str, policy: &str, scoped: bool) -> Check {
    beat(app).await;
    let parent = start(app, workflow).await;
    let mut task = next(app, "test", "workflow").await?;
    let mut child = json!({"type": "start_child_workflow", "workflow_type": "child", "queue": "kids", "arguments": envelope(Payload::Array(vec![])),
        "cancellation_policy": policy, "retry_policy": {"max_attempts": 5, "backoff_seconds": [0]}});
    let mut scope = Value::Null;
    if scoped {
        let (status, body) = call(app, &task, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
        ensure!(status == StatusCode::OK, "open: {body}");
        scope = body["scope_id"].clone();
        child["cancellation_scope_id"] = scope.clone();
    }
    finish(app, &task, json!([child])).await?;
    let mut earlier = Vec::new();
    for how in before.chars() {
        earlier.push(move_child(app, how).await?);
    }
    let (status, body) = request_cancellation(app, workflow).await;
    ensure!(status == StatusCode::ACCEPTED, "request: {status} {body}");
    for how in after.chars() {
        earlier.push(move_child(app, how).await?);
    }
    // The child's current run waits, then the parent takes the delivery.
    let waits = next(app, "kids", "workflow").await?;
    finish(app, &waits, waiting()).await?;
    let history = whole_history(app, &parent["workflow_id"], &parent["run_id"]).await;
    let asked = history.as_array().unwrap().iter().find(|event| event["event_type"] == if scoped { "CancellationScopeRequested" } else { REQUEST }).unwrap()["payload"].clone();
    let at = if scoped {
        json!({"scope_id": scope, "request_id": asked["request_id"], "sequence": 2, "call_kind": "child"})
    } else {
        json!({"request_id": asked["cancellation"]["request_id"], "sequence": 1, "call_kind": "child"})
    };
    let deliver = |task: Value, at: Value| async move {
        if scoped {
            let (_, prepared) = call(app, &task, "cancellation-scopes/prepare", at.clone()).await;
            ensure!(prepared["prepared"] == true, "prepare: {prepared}");
        }
        let (_, delivered) = call(app, &task, if scoped { "cancellation-scopes/deliver" } else { "deliver-cancellation" }, at).await;
        if delivered["delivered"] == true { Ok(()) } else { Err(format!("deliver: {} released {}", delivered["reason"], delivered["claim_released"])) }
    };
    task = next(app, "test", "workflow").await?;
    let held = deliver(task.clone(), at.clone()).await;
    let waits_for_child = policy == "wait_cancellation_completed";
    ensure!(held.is_ok() != waits_for_child, "first delivery: {held:?}");
    if waits_for_child && !held.as_ref().unwrap_err().ends_with("released true") {
        let (status, body) = call(app, &task, "fail", json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting"}})).await;
        ensure!(status == StatusCode::OK, "wait: {body}");
    }
    // Only the child's current run is asked, and it cleans up.
    let current = clean_up(app, "kids").await;
    ensure!(waits["run_id"] == current.as_str(), "{current} cleaned up");
    let history = run_history(app, &waits["workflow_id"], &json!(current)).await;
    ensure!(has(&history, "ActivityCompleted") && has(&history, "WorkflowCancelled"), "child: {}", kinds(&history));
    for run in earlier {
        let history = run_history(app, &waits["workflow_id"], &json!(run)).await;
        ensure!(!has(&history, REQUEST), "an earlier run was asked: {}", kinds(&history));
    }
    if waits_for_child {
        task = next(app, "test", "workflow").await?;
        deliver(task.clone(), at).await?;
    }
    finish(app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await?;
    let history = whole_history(app, &parent["workflow_id"], &parent["run_id"]).await;
    ensure!(has(&history, "WorkflowCancelled"), "parent: {}", kinds(&history));
    Ok(())
}

// Server #2088: a child that fails in its cleanup is not started again, as the
// new run wouldn't know of the cancellation.
#[tokio::test]
async fn a_cancelled_child_that_fails_is_not_retried() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let parent = start(&app, "no-retry").await;
    let task = next(&app, "test", "workflow").await.unwrap();
    finish(&app, &task, json!([{"type": "start_child_workflow", "workflow_type": "child", "queue": "kids", "arguments": envelope(Payload::Array(vec![])),
        "cancellation_policy": "wait_cancellation_completed", "retry_policy": {"max_attempts": 5, "backoff_seconds": [0]}}])).await.unwrap();
    finish(&app, &next(&app, "kids", "workflow").await.unwrap(), waiting()).await.unwrap();
    assert_eq!(request_cancellation(&app, "no-retry").await.0, StatusCode::ACCEPTED);
    let task = next(&app, "test", "workflow").await.unwrap();
    let at = json!({"request_id": task["cancellation_request"]["request_id"], "sequence": 1, "call_kind": "child"});
    let (_, held) = call(&app, &task, "deliver-cancellation", at.clone()).await;
    assert_eq!(held["reason"], "cancellation_waiting_for_child", "{held}");

    let child = next(&app, "kids", "workflow").await.unwrap();
    let (_, delivered) = call(&app, &child, "deliver-cancellation",
        json!({"request_id": child["cancellation_request"]["request_id"], "sequence": 1, "call_kind": "timer"})).await;
    assert_eq!(delivered["delivered"], true, "{delivered}");
    finish(&app, &child, json!([{"type": "fail_workflow", "message": "failed", "exception_type": "Boom", "exception_class": "Boom", "non_retryable": false}])).await.unwrap();

    let task = next(&app, "test", "workflow").await.unwrap();
    let (_, delivered) = call(&app, &task, "deliver-cancellation", at).await;
    assert_eq!(delivered["delivered"], true, "{delivered}");
    finish(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await.unwrap();
    let history = run_history(&app, &parent["workflow_id"], &parent["run_id"]).await;
    let started = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "ChildRunStarted").count();
    assert_eq!((started, has(&history, "WorkflowCancelled")), (1, true), "{}", kinds(&history));
    assert!(claim(&app, "kids", "workflow").await.is_null());
    runtime.close().await;
    database.remove().await;
}

// Server #2091: a history of more than 10,000 events is refused when a scope or
// a cancellation reads it. The completion that crosses the limit still closes
// the run or continues it as new, and the next run takes a request along.
#[tokio::test]
async fn a_completion_that_crosses_the_event_limit_closes_or_continues_the_run() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for (close, asked, expected) in [("complete_workflow", false, "completed"), ("continue_as_new", true, "completed")] {
        beat(&app).await;
        let workflow = format!("long-{close}");
        let run = start(&app, &workflow).await["run_id"].as_str().unwrap().parse::<ulid::Ulid>().unwrap();
        let task = next(&app, "test", "workflow").await.unwrap();
        // 9,950 earlier events, written at once.
        for batch in 0..10 {
            let values = (1..=995).map(|offset| format!("('{close:.8}-{batch}-{offset}','{run}',(SELECT last_history_sequence FROM workflow_runs WHERE id='{run}')+{offset},'SideEffectRecorded','{{}}')"))
                .collect::<Vec<_>>().join(",");
            database.execute(sqlx::AssertSqlSafe(format!("INSERT INTO workflow_history_events(id,workflow_run_id,sequence,event_type,payload) VALUES {values}"))).await;
            database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_runs SET last_history_sequence=last_history_sequence+995 WHERE id='{run}'"))).await;
        }
        if asked {
            assert_eq!(request_cancellation(&app, &workflow).await.0, StatusCode::ACCEPTED);
        }
        let mut commands = vec![json!({"type": "record_side_effect", "result": envelope(Payload::Long(1))}); 60];
        commands.push(if close == "complete_workflow" { json!({"type": close, "result": envelope(Payload::Long(1))}) } else { json!({"type": close}) });
        let (status, body) = call(&app, &task, "complete", json!({"commands": commands})).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!(expected)), "{close} {asked}: {body}");
        if asked {
            let task = next(&app, "test", "workflow").await.unwrap();
            assert_eq!((&task["workflow_id"], task["cancellation_request"].is_object()), (&json!(workflow), true), "{task}");
            finish(&app, &task, waiting()).await.unwrap();
            clean_up(&app, "test").await;
        }
    }
    runtime.close().await;
    database.remove().await;
}
