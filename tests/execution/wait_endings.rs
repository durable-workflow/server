//! What can end a wait, in one table. A row is how the wait stands, a column
//! is what arrives. In each cell the workflow has to get its task, history has
//! to give the right reason, and the run has to go on to its next step and
//! close.
//!
//! The worker below answers as the SDKs do. It replays the history of its
//! claim and holds no other state. It opens the conditions that are still false
//! again, and says with `resolve_condition_wait` which ones came true. An
//! `Untold` worker says so only after an update, as SDKs did before
//! `settle_any_condition_wait`. With nothing to add, a worker acknowledges the
//! task as waiting for history.
use super::*;
use std::time::Duration;

const PROTOCOL: &str = "1.20";

/// How the wait stands. The wait under test is always member `a`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stands {
    Alone,
    /// Beside a condition that was opened later and stays false.
    Older,
    /// Beside a condition that was opened later and comes true with it.
    OlderBothTrue,
    /// `race([other, a])`, where `other` is a timer or a child workflow.
    Race,
    /// The same race after a round that its timer won, with `a` still open.
    SecondRound,
    /// The race, beside a condition that was opened later and comes true with `a`.
    RaceOlder,
    /// `all([a, b])`: `b` is a condition that needs one more input.
    All,
    /// `all([a, step])`: a timer, an activity or a child workflow.
    AllWithStep,
    /// `all([all([a, b]), activity])`: `b` comes true with `a`.
    Nested,
    /// Alone in a cancellation scope.
    Scope,
    /// The race in a cancellation scope.
    ScopeRace,
    /// A wait for a named signal: alone, racing a child workflow, in a scope.
    Signal,
    SignalRace,
    SignalScope,
}
use Stands::*;

/// What arrives while the wait is open.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Arrives {
    Signal,
    Update,
    /// The run is cancelled, with time for cleanup.
    Cancellation,
    /// The workflow cancels the scope around the wait.
    ScopeCancellation,
    /// The timer, child workflow or activity beside the wait ends.
    Timer,
    Child,
    Activity,
    /// The wait's own time limit.
    Limit,
}

impl Stands {
    fn scoped(self) -> bool {
        matches!(self, Scope | ScopeRace | SignalScope)
    }

    fn race(self) -> bool {
        matches!(self, Race | SecondRound | RaceOlder | ScopeRace | SignalRace)
    }

    fn signal(self) -> bool {
        matches!(self, Signal | SignalRace | SignalScope)
    }

    fn takes(self, arrives: Arrives) -> bool {
        match arrives {
            Arrives::Signal | Arrives::Cancellation | Arrives::Limit => true,
            Arrives::Update => !self.signal(),
            Arrives::ScopeCancellation => self.scoped(),
            Arrives::Timer => (self.race() && self != SignalRace) || self == AllWithStep,
            Arrives::Child => self.race() || self == AllWithStep,
            Arrives::Activity => matches!(self, AllWithStep | Nested),
        }
    }
}

struct Member {
    name: &'static str,
    kind: &'static str,
    /// A condition is true from this many inputs on.
    need: usize,
    limited: bool,
}

struct Case<'a> {
    app: &'a Router,
    database: &'a TestDatabase,
    stands: Stands,
    reopened: bool,
    arrives: Arrives,
    workflow: String,
    run: Value,
    scope: Value,
    /// Whether the worker says which conditions a signal made true.
    tells: bool,
    /// The members in the order the workflow opens them.
    members: Vec<Member>,
    /// The sequence of the first member.
    base: i64,
    log: Vec<String>,
}

type Cell = std::result::Result<(), String>;

fn of<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

fn names(history: &Value) -> String {
    history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap()).collect::<Vec<_>>().join(" ")
}

fn occurrence(name: &str) -> String {
    format!("wait:{name}")
}

/// The last opening of a condition, and how that opening ended.
fn condition<'a>(history: &'a Value, name: &str) -> (Option<&'a Value>, Option<&'a Value>) {
    let mine = |event: &&Value| event["payload"]["condition_wait_occurrence_id"] == occurrence(name).as_str();
    let opened = of(history, "ConditionWaitOpened").into_iter().rfind(mine);
    let id = opened.map(|event| &event["payload"]["condition_wait_id"]);
    let ended = history.as_array().unwrap().iter().find(|event| {
        matches!(event["event_type"].as_str(), Some("ConditionWaitSatisfied" | "ConditionWaitTimedOut" | "ConditionWaitCancelled"))
            && Some(&event["payload"]["condition_wait_id"]) == id
    });
    (opened, ended)
}

/// Whether a condition's own time limit has passed.
fn limit_passed(history: &Value, name: &str) -> bool {
    let (opened, _) = condition(history, name);
    opened.is_some_and(|opened| of(history, "TimerFired").iter().any(|fired| {
        fired["payload"]["timer_kind"] == "condition_timeout"
            && fired["payload"]["condition_wait_id"] == opened["payload"]["condition_wait_id"]
    }))
}

fn inputs(history: &Value) -> usize {
    of(history, "SignalReceived").len() + of(history, "UpdateApplied").len()
}

async fn worker_call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, PROTOCOL).await
}

async fn poll_queue(app: &Router, worker: &str, queue: &str, kind: &str) -> Value {
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id": worker, "task_queue": queue, "timeout_seconds": 0}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

async fn workers(app: &Router) {
    for (worker, queue, workflow) in [("w", "test", "echo"), ("c", "children", "child")] {
        let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": worker, "task_queue": queue,
            "runtime": "typescript", "supported_workflow_types": [workflow], "supported_activity_types": ["act"],
            "capabilities": ["cooperative_cancellation", "workflow_updates", "condition_wait_update_settlement", "grouped_condition_wait_replay"],
            "workflow_command_contracts": {workflow: {"signals": ["go"], "signal_contracts": [{"name": "go", "parameters": []}],
                "updates": ["set"], "update_validators": [], "update_contracts": [{"name": "set", "parameters": []}]}}}), PROTOCOL).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
}

fn frame(prefix: &str, kind: &str, base: i64, size: i64, index: i64) -> Value {
    json!({"parallel_group_id": format!("{prefix}:{base}:{size}"), "parallel_group_kind": kind,
        "parallel_group_base_sequence": base, "parallel_group_size": size, "parallel_group_index": index})
}

fn grouped(mut command: Value, path: Vec<Value>) -> Value {
    command.as_object_mut().unwrap().extend(path.last().unwrap().as_object().unwrap().clone());
    command["parallel_group_path"] = json!(path);
    command
}

impl<'a> Case<'a> {
    async fn new(app: &'a Router, database: &'a TestDatabase, workflow: &str, stands: Stands, reopened: bool, arrives: Arrives) -> Case<'a> {
        let workflow = workflow.to_lowercase();
        let run = start(app, &workflow).await;
        let need = 1 + usize::from(reopened);
        // In the limit's column nothing else ends `a`.
        let limit = arrives == Arrives::Limit;
        let condition = |name, need, limited| Member { name, kind: if stands.signal() { "signal" } else { "condition" }, need, limited };
        let a = condition("a", if limit { usize::MAX } else { need }, limit);
        let step = |other| Member { name: "step", need: 0, limited: false, kind: match arrives {
            Arrives::Timer => "timer", Arrives::Child => "child", Arrives::Activity => "activity", _ => other } };
        let members = match stands {
            Alone | Scope | Signal | SignalScope => vec![a],
            Older => vec![a, condition("newer", usize::MAX, false)],
            OlderBothTrue => vec![a, condition("newer", need, false)],
            Race | SecondRound | ScopeRace => vec![step("timer"), a],
            SignalRace => vec![step("child"), a],
            RaceOlder => vec![step("timer"), a, condition("newer", need, false)],
            // `b` comes true before `a` reaches its limit.
            All => vec![a, condition("b", if limit { need } else { need + 1 }, false)],
            AllWithStep => vec![a, step("activity")],
            Nested => vec![a, condition("b", need, false), step("activity")],
        };
        let base = 1 + i64::from(stands.scoped());
        Case { app, database, stands, reopened, arrives, workflow, run, tells: true, scope: Value::Null, members, base, log: Vec::new() }
    }

    async fn history(&self) -> Value {
        run_history(self.app, &self.run["workflow_id"], &self.run["run_id"]).await
    }

    fn command(&self, index: usize) -> Value {
        let member = &self.members[index];
        let mut command = match member.kind {
            "timer" => json!({"type": "start_timer", "delay_seconds": 3600}),
            "activity" => json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))}),
            "child" => json!({"type": "start_child_workflow", "workflow_type": "child", "queue": "children",
                "cancellation_policy": "try_cancel", "arguments": envelope(Payload::Array(vec![]))}),
            "signal" => json!({"type": "open_signal_wait", "signal_name": "go"}),
            _ => json!({"type": "open_condition_wait", "condition_key": member.name,
                "condition_wait_occurrence_id": occurrence(member.name)}),
        };
        if member.limited {
            command["timeout_seconds"] = json!(3600);
        }
        if !self.scope.is_null() {
            command["cancellation_scope_id"] = self.scope.clone();
        }
        let (base, at) = (self.base, index as i64);
        match self.stands {
            _ if self.stands.race() && index < 2 => {
                let mut entry = frame("select-calls", "mixed", base, 2, at);
                entry.as_object_mut().unwrap().extend(json!({"parallel_group_mode": "select", "selection_member_key": member.name,
                    "selection_member_index": index, "selection_member_base_sequence": base + at, "selection_member_size": 1,
                    "selection_member_kind": member.kind}).as_object().unwrap().clone());
                grouped(command, vec![entry])
            }
            All => grouped(command, vec![frame("parallel-calls", "condition", base, 2, at)]),
            AllWithStep => grouped(command, vec![frame("parallel-calls", "mixed", base, 2, at)]),
            Nested => {
                let mut path = vec![frame("parallel-calls", "mixed", base, 3, at)];
                if index < 2 {
                    path.push(frame("parallel-calls", "condition", base, 2, at));
                }
                grouped(command, path)
            }
            _ => command,
        }
    }

    async fn claim(&mut self) -> std::result::Result<Value, String> {
        for _ in 0..80 {
            let task = poll_queue(self.app, "w", "test", "workflow").await;
            if task.is_object() {
                assert_eq!(task["run_id"], self.run["run_id"], "{}", self.workflow);
                self.log.push(format!("task for {}", task["resume_source_kind"].as_str().unwrap_or("start")));
                return Ok(task);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Err("the workflow gets no task".to_owned())
    }

    async fn no_task(&mut self) -> Cell {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let task = poll_queue(self.app, "w", "test", "workflow").await;
        if task.is_null() { Ok(()) } else { Err(format!("a task for {} too early", task["resume_source_kind"])) }
    }

    async fn complete(&mut self, task: &Value, commands: Vec<Value>) -> std::result::Result<Value, String> {
        if commands.is_empty() {
            let (status, body) = worker_call(self.app, task, "fail", json!({"failure": {"type": "WorkflowTaskWaitingForHistory",
                "message": "Workflow task waiting for scheduled history."}})).await;
            self.log.push(format!("acknowledged: {}", status.as_u16()));
            return if body["outcome"] == "waiting_for_history" { Ok(body) } else { Err(format!("the acknowledgement is refused: {body}")) };
        }
        let sent = commands.iter().map(|command| command["type"].as_str().unwrap()).collect::<Vec<_>>().join("+");
        let (status, body) = worker_call(self.app, task, "complete", json!({"commands": commands})).await;
        self.log.push(format!("{sent}: {}", status.as_u16()));
        if status == StatusCode::OK { Ok(body) } else { Err(format!("{sent} is refused: {} {}", status.as_u16(), body["reason"])) }
    }

    async fn signal(&self) {
        let (status, body) = request(self.app, "POST", &format!("/api/workflows/{}/signal/go", self.workflow),
            json!({"input": envelope(Payload::Array(vec![]))})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    }

    async fn update(&self) {
        let (status, body) = request(self.app, "POST", &format!("/api/workflows/{}/update/set", self.workflow),
            json!({"input": envelope(Payload::Array(vec![])), "wait_for": "accepted"})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    }

    async fn fire(&self, sequence: i64) {
        let before = of(&self.history().await, "TimerFired").len();
        self.database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_run_timers SET fire_at='2000-01-01 00:00:00' \
            WHERE status='pending' AND sequence={sequence} AND workflow_run_id='{}'", self.run["run_id"].as_str().unwrap()))).await;
        for _ in 0..400 {
            if of(&self.history().await, "TimerFired").len() > before {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{}: no timer fires at {sequence}: {}", self.workflow, self.history().await);
    }

    /// The timer, activity or child workflow beside the wait ends.
    async fn step_ends(&self) {
        let index = self.members.iter().position(|member| member.name == "step").unwrap();
        match self.members[index].kind {
            "timer" => self.fire(self.base + index as i64).await,
            "child" => {
                let task = poll_queue(self.app, "c", "children", "workflow").await;
                let (status, body) = worker_call(self.app, &task, "complete",
                    json!({"commands": [{"type": "complete_workflow", "result": envelope(Payload::Null)}]})).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            _ => self.activity_ends().await,
        }
    }

    async fn activity_ends(&self) {
        let task = poll_queue(self.app, "w", "test", "activity").await;
        assert!(task.is_object(), "{}: no activity task", self.workflow);
        redrive::complete_activity(self.app, &task).await;
    }

    /// A member's end as the workflow sees it: `Some(true)` when it has ended.
    fn ended(&self, index: usize, history: &Value) -> bool {
        let member = &self.members[index];
        let at = |kind: &str| of(history, kind).iter().any(|event| {
            event["payload"]["sequence"] == self.base + index as i64 && event["payload"]["timer_kind"].is_null()
        });
        match member.kind {
            "timer" => at("TimerFired"),
            "activity" => at("ActivityCompleted"),
            "child" => at("ChildRunCompleted"),
            "signal" => inputs(history) >= member.need || of(history, "TimerFired").iter()
                .any(|event| event["payload"]["timer_kind"] == "signal_timeout"),
            _ => inputs(history) >= member.need || limit_passed(history, member.name)
                || condition(history, member.name).1.is_some_and(|event| event["event_type"] != "ConditionWaitCancelled"),
        }
    }

    /// Whether the workflow goes on past the wait.
    fn passed(&self, history: &Value) -> bool {
        let ended = |index| self.ended(index, history);
        match self.stands {
            Alone | Older | OlderBothTrue | Scope | Signal | SignalScope => ended(0),
            Race | SecondRound | ScopeRace | SignalRace => ended(0) || ended(1),
            // The workflow awaits the newer condition first, unless it never comes true.
            RaceOlder => (ended(0) || ended(1)) && (ended(2) || matches!(self.arrives, Arrives::Timer | Arrives::Child | Arrives::Limit)),
            All | AllWithStep => ended(0) && ended(1),
            Nested => ended(0) && ended(1) && ended(2),
        }
    }

    /// Replays the claim's history and answers as an SDK does. True once the
    /// workflow is past the wait.
    async fn turn(&mut self) -> std::result::Result<bool, String> {
        let task = self.claim().await?;
        self.answer(&task).await
    }

    async fn answer(&mut self, task: &Value) -> std::result::Result<bool, String> {
        if let Some(update) = task["workflow_update_id"].as_str() {
            self.complete(task, vec![json!({"type": "complete_update", "update_id": update, "result": envelope(Payload::Null)})]).await?;
            return Ok(false);
        }
        let history = task["history_events"].clone();
        let after_signal = task["resume_source_kind"] == "workflow_signal";
        let passed = self.passed(&history);
        // A condition that lost its race has nothing left to end.
        let lost = self.stands.race() && of(&history, "SelectionResolved").iter()
            .any(|event| event["payload"]["selection_group_base_sequence"] == self.base && event["payload"]["member_key"] != "a");
        let mut commands = Vec::new();
        for (index, member) in self.members.iter().enumerate().filter(|(_, member)| member.kind == "condition") {
            let (opened, ended) = condition(&history, member.name);
            if ended.is_some() || limit_passed(&history, member.name) || (lost && member.name == "a") {
                continue;
            }
            if inputs(&history) < member.need {
                if !passed {
                    commands.push(self.command(index));
                }
            } else if self.tells || !after_signal {
                commands.push(json!({"type": "resolve_condition_wait", "condition_wait_id": opened.unwrap()["payload"]["condition_wait_id"],
                    "satisfied": true, "input_receipt_sequence": of(&history, if after_signal { "SignalReceived" } else { "UpdateAccepted" })
                        .last().unwrap()["sequence"]}));
            }
        }
        commands.sort_by_key(|command| command["type"] != "resolve_condition_wait");
        if passed {
            commands.push(json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))}));
        }
        self.complete(task, commands).await?;
        Ok(passed)
    }

    /// A first round of the race that its timer wins; `a` stays open.
    async fn lost_round(&mut self, task: &Value) -> std::result::Result<Value, String> {
        self.complete(task, vec![self.command(0), self.command(1)]).await?;
        self.fire(self.base).await;
        self.base += 2;
        self.claim().await
    }

    async fn run(&mut self) -> Cell {
        let mut task = self.claim().await?;
        if self.stands.scoped() {
            let (status, opened) = worker_call(self.app, &task, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
            assert_eq!(status, StatusCode::OK, "{opened}");
            self.scope = opened["scope_id"].clone();
        }
        if self.stands == SecondRound {
            let kind = std::mem::replace(&mut self.members[0].kind, "timer");
            let name = std::mem::replace(&mut self.members[1].name, "first");
            task = self.lost_round(&task).await?;
            (self.members[0].kind, self.members[1].name) = (kind, name);
        }
        let mut commands: Vec<_> = (0..self.members.len()).map(|index| self.command(index)).collect();
        let cancel = json!({"type": "request_scope_cancellation", "scope_id": self.scope, "reason": "stop", "cleanup_timeout_seconds": 300});
        if self.arrives == Arrives::ScopeCancellation && !self.reopened {
            commands.push(cancel.clone());
        }
        self.complete(&task, commands).await?;
        if self.reopened {
            self.signal().await;
            if self.arrives == Arrives::ScopeCancellation {
                let task = self.claim().await?;
                let mut commands: Vec<_> = (0..self.members.len()).filter(|index| self.members[*index].kind == "condition")
                    .map(|index| self.command(index)).collect();
                commands.push(cancel);
                self.complete(&task, commands).await?;
            } else if self.turn().await? {
                return Err("the workflow passes a wait that is false".to_owned());
            }
        }
        match self.arrives {
            Arrives::Cancellation | Arrives::ScopeCancellation => return self.cancelled().await,
            Arrives::Signal => self.signal().await,
            Arrives::Update => self.update().await,
            Arrives::Timer | Arrives::Child | Arrives::Activity => self.step_ends().await,
            Arrives::Limit => {
                if self.stands == All {
                    // `b` first: `a` still has to reach its limit.
                    self.signal().await;
                    self.turn().await?;
                }
                let index = self.members.iter().position(|member| member.name == "a").unwrap();
                let history = self.history().await;
                let at = condition(&history, "a").0.and_then(|opened| opened["payload"]["sequence"].as_i64());
                self.fire(at.unwrap_or(self.base + index as i64)).await;
            }
        }
        // A group goes on with its last member only.
        match (self.stands, self.arrives) {
            (AllWithStep | Nested, Arrives::Timer | Arrives::Child | Arrives::Activity) => {
                self.no_task().await?;
                self.signal().await;
            }
            (Nested, Arrives::Limit) => {
                self.signal().await;
                self.turn().await?;
                self.step_ends().await;
            }
            (AllWithStep, Arrives::Limit) => self.step_ends().await,
            (AllWithStep | Nested, _) => {
                self.group_turns().await?;
                self.step_ends().await;
            }
            (All, Arrives::Signal | Arrives::Update) => {
                self.group_turns().await?;
                self.signal().await;
            }
            _ => {}
        }
        self.goes_on().await
    }

    /// The workflow passes the wait, takes its next step, and the run closes.
    async fn goes_on(&mut self) -> Cell {
        let mut turns = 0;
        while !self.turn().await? {
            turns += 1;
            if turns > 4 {
                return Err("the workflow never passes the wait".to_owned());
            }
        }
        self.activity_ends().await;
        for _ in 0..4 {
            let task = self.claim().await?;
            let next = of(&task["history_events"], "ActivityScheduled").last().unwrap()["payload"]["sequence"].clone();
            let done = of(&task["history_events"], "ActivityCompleted").iter().any(|event| event["payload"]["sequence"] == next);
            if done {
                let body = self.complete(&task, vec![json!({"type": "complete_workflow", "result": envelope(Payload::Null)})]).await?;
                if body["run_status"] != "completed" {
                    return Err(format!("the run doesn't close: {body}"));
                }
                return self.reason().await;
            }
            self.complete(&task, vec![]).await?;
        }
        Err("the workflow doesn't see its next step end".to_owned())
    }

    /// The tasks of one input that doesn't end the whole group.
    async fn group_turns(&mut self) -> Cell {
        self.turn().await?;
        if self.arrives == Arrives::Update {
            self.turn().await?;
        }
        Ok(())
    }

    async fn cancelled(&mut self) -> Cell {
        let scope_request = self.arrives == Arrives::ScopeCancellation;
        if !scope_request {
            let (status, body) = request(self.app, "POST", &format!("/api/workflows/{}/request-cancellation", self.workflow),
                json!({"reason": "stop", "cleanup_timeout_seconds": 300})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        }
        let task = self.claim().await?;
        let history = task["history_events"].clone();
        // The boundary is the group, or a lone wait's last opening.
        let race = self.stands.race();
        let last = |name| condition(&history, name).0.and_then(|opened| opened["payload"]["sequence"].as_i64());
        let mut at = match self.stands {
            _ if race => json!({"sequence": self.base, "call_kind": "parallel", "sequence_span": 2}),
            All | AllWithStep => json!({"sequence": self.base, "call_kind": "parallel", "sequence_span": 2}),
            Nested => json!({"sequence": self.base, "call_kind": "parallel", "sequence_span": 3}),
            _ => json!({"sequence": last("a").unwrap_or(self.base), "call_kind": self.members[0].kind}),
        };
        let event = if self.stands.scoped() {
            let requested = of(&history, "CancellationScopeRequested").first().copied().ok_or("no request reaches the scope")?;
            at["scope_id"] = self.scope.clone();
            at["request_id"] = requested["payload"]["request_id"].clone();
            let (status, body) = worker_call(self.app, &task, "cancellation-scopes/prepare", at.clone()).await;
            if body["prepared"] != true {
                return Err(format!("the delivery is refused: {} {}", status.as_u16(), body["reason"]));
            }
            let (status, body) = worker_call(self.app, &task, "cancellation-scopes/deliver", at).await;
            if body["delivered"] != true {
                return Err(format!("the delivery is refused: {} {}", status.as_u16(), body["reason"]));
            }
            "CancellationScopeDelivered"
        } else {
            at["request_id"] = of(&history, "CooperativeCancellationRequested")[0]["payload"]["cancellation"]["request_id"].clone();
            let (status, body) = worker_call(self.app, &task, "deliver-cancellation", at).await;
            if body["delivered"] != true {
                return Err(format!("the delivery is refused: {} {}", status.as_u16(), body["reason"]));
            }
            "CooperativeCancellationDelivered"
        };
        let body = self.complete(&task, vec![json!({"type": "complete_workflow", "result": envelope(Payload::Null)})]).await?;
        let expected = if scope_request { "completed" } else { "cancelled" };
        if body["run_status"] != expected {
            return Err(format!("the run doesn't close as {expected}: {}", body["run_status"]));
        }
        let history = self.history().await;
        if of(&history, event).len() != 1 || !of(&history, "SelectionResolved").is_empty() {
            return Err("history gives another reason".to_owned());
        }
        self.no_task().await
    }

    /// Whether history gives the reason that ended the wait.
    async fn reason(&self) -> Cell {
        let history = self.history().await;
        let step_wins = self.stands.race() && matches!(self.arrives, Arrives::Timer | Arrives::Child);
        let wrong = |what: String| Err(format!("history: {what}"));
        if self.stands.signal() {
            let (applied, fired) = (of(&history, "SignalApplied").len(), of(&history, "TimerFired").iter()
                .filter(|event| event["payload"]["timer_kind"] == "signal_timeout").count());
            let expected = match self.arrives { Arrives::Signal => (1, 0), Arrives::Limit => (0, 1), _ => (0, 0) };
            if (applied, fired) != expected {
                return wrong(format!("{applied} signals applied and {fired} limits passed, not {expected:?}"));
            }
        } else {
            for member in self.members.iter().filter(|member| member.kind == "condition") {
                // A condition that lost its race may still come true later.
                if step_wins && member.name == "a" {
                    continue;
                }
                let ended = condition(&history, member.name).1.map(|event| event["event_type"].as_str().unwrap());
                // The limit's reason is its `TimerFired`.
                let limit = member.name == "a" && self.arrives == Arrives::Limit;
                if limit != limit_passed(&history, member.name) {
                    return wrong(format!("condition {} has no limit that passed", member.name));
                }
                let expected = if inputs(&history) >= member.need {
                    Some("ConditionWaitSatisfied")
                } else {
                    None
                };
                if ended != expected {
                    return wrong(format!("condition {} ends with {ended:?}, not {expected:?}", member.name));
                }
            }
            if self.arrives == Arrives::Update {
                let receipt = &of(&history, "UpdateAccepted")[0]["sequence"];
                let ended = condition(&history, "a").1.unwrap();
                if &ended["payload"]["input_receipt_sequence"] != receipt {
                    return wrong("the update isn't named".to_owned());
                }
            }
        }
        if self.stands.race() {
            let decided: Vec<_> = of(&history, "SelectionResolved").into_iter()
                .filter(|event| event["payload"]["selection_group_base_sequence"] == self.base).collect();
            let winner = if step_wins { "step" } else { "a" };
            if decided.len() != 1 || decided[0]["payload"]["member_key"] != winner {
                return wrong(format!("the race is won by {:?}, not {winner}",
                    decided.iter().map(|event| event["payload"]["member_key"].as_str().unwrap_or("?")).collect::<Vec<_>>()));
            }
        }
        Ok(())
    }
}

/// The cells that fail, each with its issue. Whether a signal left the wait
/// false before makes no difference in any of them.
const FAILING: &[(&[Stands], Arrives, u32)] = &[
    // A cancellation isn't delivered at a group with a condition, a signal
    // wait or a child workflow.
    (&[Race, SecondRound, RaceOlder, All, AllWithStep, Nested, SignalRace], Arrives::Cancellation, 2049),
];

const COLUMNS: [Arrives; 8] = [Arrives::Signal, Arrives::Update, Arrives::Cancellation, Arrives::ScopeCancellation,
    Arrives::Timer, Arrives::Child, Arrives::Activity, Arrives::Limit];

async fn row(stands: Stands) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let mut wrong = Vec::new();
    for (reopened, tells) in [(false, true), (true, true), (false, false), (true, false)] {
        // A wait for a named signal has nothing to say, and isn't opened again.
        if (reopened || !tells) && stands.signal() {
            continue;
        }
        for arrives in COLUMNS.into_iter().filter(|arrives| stands.takes(*arrives) && (tells || *arrives == Arrives::Signal)) {
            let mut case = Case::new(&app, &database, &format!("{stands:?}-{reopened}-{arrives:?}-{tells}"), stands, reopened, arrives).await;
            case.tells = tells;
            let outcome = case.run().await;
            let issue = FAILING.iter().find(|(rows, column, _)| rows.contains(&stands) && *column == arrives).map(|(.., issue)| *issue)
                // The Server can't know what the worker leaves out.
                .or((!tells && matches!(stands, Older | OlderBothTrue | RaceOlder)).then_some(2158));
            if outcome.is_ok() != issue.is_none() {
                wrong.push(format!("{stands:?}, reopened={reopened}, {arrives:?}, tells={tells}: {outcome:?} (known: {issue:?})\n    {}\n    {}",
                    case.log.join("; "), names(&case.history().await)));
            }
            // Nothing of this cell is left for the next one.
            let _ = request(&app, "POST", &format!("/api/workflows/{}/terminate", case.workflow), json!({})).await;
            while poll_queue(&app, "w", "test", "activity").await.is_object() {}
            while poll_queue(&app, "c", "children", "workflow").await.is_object() {}
        }
    }
    runtime.close().await;
    database.remove().await;
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

macro_rules! rows {
    ($($name:ident: $stands:expr;)*) => { $(#[tokio::test] async fn $name() { row($stands).await; })* };
}

rows! {
    a_wait_alone: Alone;
    a_wait_older_than_an_open_one: Older;
    a_wait_older_than_one_that_ends_with_it: OlderBothTrue;
    a_wait_in_a_race: Race;
    a_wait_in_a_second_round_of_a_race: SecondRound;
    a_wait_in_a_race_older_than_an_open_wait: RaceOlder;
    a_wait_beside_another_in_all: All;
    a_wait_beside_a_step_in_all: AllWithStep;
    a_wait_in_a_nested_group: Nested;
    a_wait_in_a_scope: Scope;
    a_wait_in_a_race_in_a_scope: ScopeRace;
    a_signal_wait_alone: Signal;
    a_signal_wait_in_a_race: SignalRace;
    a_signal_wait_in_a_scope: SignalScope;
}

/// A race that is decided while a worker holds the task of the input that made
/// its condition true. The first outcome in history stays the winner: the
/// worker's answer is refused, and its next try goes on with the child.
#[tokio::test]
async fn a_race_decided_meanwhile_keeps_its_winner() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for input in [Arrives::Signal, Arrives::Update] {
        let mut case = Case::new(&app, &database, &format!("meanwhile-{input:?}"), Race, false, Arrives::Child).await;
        let first = case.claim().await.unwrap();
        case.complete(&first, vec![case.command(0), case.command(1)]).await.unwrap();
        if input == Arrives::Signal {
            case.signal().await;
        } else {
            case.update().await;
            assert_eq!(case.turn().await, Ok(false));
        }
        let held = case.claim().await.unwrap();
        case.step_ends().await;
        let refused = case.answer(&held).await.unwrap_err();
        assert!(refused.contains("409"), "{input:?}: {refused}");
        // The worker reports the refusal. After a signal the Server has
        // already taken the task back.
        let _ = worker_call(&app, &held, "fail", json!({"failure": {"type": "ServerException", "message": refused}})).await;
        assert_eq!(case.goes_on().await, Ok(()), "{input:?}: {}\n{}", case.log.join("; "), names(&case.history().await));
    }
    runtime.close().await;
    database.remove().await;
}

/// The last other member of a group ends while a worker holds the task that
/// ends the group's condition. That worker can't see it, so the workflow needs
/// another task.
#[tokio::test]
async fn a_group_completed_meanwhile_gets_its_task() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let mut wrong = Vec::new();
    for step in [Arrives::Timer, Arrives::Child, Arrives::Activity] {
        for (input, tells) in [(Arrives::Signal, true), (Arrives::Signal, false), (Arrives::Update, true)] {
            let label = format!("{step:?}-{input:?}-{tells}");
            let mut case = Case::new(&app, &database, &format!("completed-{label}"), AllWithStep, false, step).await;
            case.tells = tells;
            let first = case.claim().await.unwrap();
            case.complete(&first, vec![case.command(0), case.command(1)]).await.unwrap();
            if input == Arrives::Signal {
                case.signal().await;
            } else {
                case.update().await;
                assert_eq!(case.turn().await, Ok(false));
            }
            let held = case.claim().await.unwrap();
            case.step_ends().await;
            assert_eq!(case.answer(&held).await, Ok(false), "{label}");
            if let Err(reason) = case.goes_on().await {
                wrong.push(format!("{label}: {reason}: {}\n{}", case.log.join("; "), names(&case.history().await)));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    runtime.close().await;
    database.remove().await;
}

/// What `resolve_condition_wait` may not claim. A refusal records nothing.
#[tokio::test]
async fn a_condition_ends_only_with_an_input_it_was_evaluated_with() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let mut case = Case::new(&app, &database, "refused", Older, false, Arrives::Limit).await;
    let first = case.claim().await.unwrap();
    // An update that was applied before the wait opened.
    case.update().await;
    case.complete(&first, vec![json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))})]).await.unwrap();
    let task = case.claim().await.unwrap();
    case.answer(&task).await.unwrap();
    case.activity_ends().await;
    let task = case.claim().await.unwrap();
    case.complete(&task, vec![case.command(0), case.command(1)]).await.unwrap();
    case.signal().await;
    let task = case.claim().await.unwrap();
    let history = case.history().await;
    let at = |kind: &str| of(&history, kind)[0]["sequence"].clone();
    let wait = condition(&history, "a").0.unwrap()["payload"]["condition_wait_id"].clone();
    let resolve = |wait: &Value, extra: Value| {
        let mut command = json!({"type": "resolve_condition_wait", "condition_wait_id": wait, "satisfied": true});
        command.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        command
    };
    for (command, what) in [
        (resolve(&wait, json!({})), "no input"),
        (resolve(&wait, json!({"input_receipt_sequence": at("UpdateAccepted")})), "an earlier update"),
        (resolve(&wait, json!({"input_receipt_sequence": at("ActivityCompleted")})), "an event that is no input"),
        (resolve(&json!("unknown"), json!({"input_receipt_sequence": at("SignalReceived")})), "an unknown wait"),
        (json!({"type": "resolve_condition_wait", "condition_wait_id": wait, "satisfied": false}), "a limit that hasn't passed"),
    ] {
        let refused = case.complete(&task, vec![command]).await.unwrap_err();
        assert!(refused.contains("409 \"condition_wait_outcome_mismatch\""), "{what}: {refused}");
        assert_eq!(case.history().await, history, "{what}");
    }
    // The same signal can end both waits, each once.
    let receipt = json!({"input_receipt_sequence": at("SignalReceived")});
    let twice = case.complete(&task, vec![resolve(&wait, receipt.clone()), resolve(&wait, receipt.clone())]).await.unwrap_err();
    assert!(twice.contains("condition_wait_outcome_mismatch"), "{twice}");
    let newer = condition(&history, "newer").0.unwrap()["payload"]["condition_wait_id"].clone();
    case.complete(&task, vec![resolve(&wait, receipt.clone()), resolve(&newer, receipt)]).await.unwrap();
    let history = case.history().await;
    let ended: Vec<_> = of(&history, "ConditionWaitSatisfied").iter().map(|event| event["payload"]["condition_wait_id"].clone()).collect();
    assert_eq!(ended, [wait, newer], "{history}");
    // The time limit of the first is over with it.
    assert_eq!(of(&history, "TimerCancelled").len(), 1, "{history}");
    runtime.close().await;
    database.remove().await;
}

/// An input made the condition true, and then the run's cancellation is
/// requested before a worker answers. The wait is over, so the workflow goes on
/// and meets the cancellation at its next wait.
#[tokio::test]
async fn a_condition_met_before_a_cancellation_request_ends_its_wait() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for stands in [Alone, Older, Race] {
        for input in [Arrives::Signal, Arrives::Update] {
            let label = format!("{stands:?}-{input:?}");
            let mut case = Case::new(&app, &database, &format!("requested-{label}"), stands, false, input).await;
            let first = case.claim().await.unwrap();
            case.complete(&first, (0..case.members.len()).map(|index| case.command(index)).collect()).await.unwrap();
            if input == Arrives::Signal {
                case.signal().await;
            } else {
                case.update().await;
                assert_eq!(case.turn().await, Ok(false), "{label}");
            }
            let (status, body) = request(&app, "POST", &format!("/api/workflows/{}/request-cancellation", case.workflow),
                json!({"reason": "stop", "cleanup_timeout_seconds": 300})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let task = case.claim().await.unwrap();
            assert!(task["cancellation_request"].is_object(), "{label}: {task}");
            assert_eq!(case.answer(&task).await, Ok(true), "{label}: {}", case.log.join("; "));
            let history = case.history().await;
            let ended = condition(&history, "a").1.map(|event| event["event_type"].clone());
            assert_eq!(ended, Some(json!("ConditionWaitSatisfied")), "{label}: {}", names(&history));
            assert!(of(&history, "CooperativeCancellationDelivered").is_empty(), "{label}");
            let (status, body) = request(&app, "POST", &format!("/api/workflows/{}/terminate", case.workflow), json!({"reason": "seen"})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }
    runtime.close().await;
    database.remove().await;
}
