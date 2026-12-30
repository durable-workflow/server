//! What can end a wait, in one table. A row is how the wait stands, a column
//! is what arrives. In each cell the workflow has to get its task, history has
//! to give the right reason, and the run has to go on to its next step and
//! close.
//!
//! The worker below answers as the SDKs do. It replays the history of its
//! claim and holds no other state. In each task it evaluates every condition
//! that is still open, names the ones that are true with
//! `resolve_condition_wait`, says nothing about the others, and goes on in the
//! same completion. With nothing to add, it acknowledges the task as waiting for
//! history.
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
    /// A signal that leaves the wait open came first.
    earlier: bool,
    arrives: Arrives,
    workflow: String,
    run: Value,
    scope: Value,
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

/// A condition's only opening, and its end.
fn condition<'a>(history: &'a Value, name: &str) -> (Option<&'a Value>, Option<&'a Value>) {
    let opened = of(history, "ConditionWaitOpened").into_iter().find(|event| event["payload"]["condition_key"] == name);
    let id = opened.map(|event| &event["payload"]["condition_wait_id"]);
    let ended = history.as_array().unwrap().iter().find(|event| {
        matches!(event["event_type"].as_str(), Some("ConditionWaitSatisfied" | "ConditionWaitCancelled"))
            && Some(&event["payload"]["condition_wait_id"]) == id
    });
    (opened, ended)
}

/// Ends the condition wait that opened at this sequence.
fn resolve(sequence: &Value) -> Value {
    json!({"type": "resolve_condition_wait", "sequence": sequence})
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
    of(history, "SignalApplied").len() + of(history, "UpdateApplied").len()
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
            "capabilities": ["cooperative_cancellation", "workflow_updates", "local_activities"],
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
    async fn new(app: &'a Router, database: &'a TestDatabase, workflow: &str, stands: Stands, earlier: bool, arrives: Arrives) -> Case<'a> {
        let workflow = workflow.to_lowercase();
        let run = start(app, &workflow).await;
        let need = 1 + usize::from(earlier);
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
        Case { app, database, stands, earlier, arrives, workflow, run, scope: Value::Null, members, base, log: Vec::new() }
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
            _ => json!({"type": "open_condition_wait", "condition_key": member.name}),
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

    async fn input(&self, input: Arrives) {
        if input == Arrives::Update { self.update().await } else { self.signal().await }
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
        let history = task["history_events"].clone();
        let mut commands = Vec::new();
        let update = applied_update(task);
        if !update.is_null() {
            commands.push(json!({"type": "complete_update", "update_id": update, "result": envelope(Payload::Null)}));
        }
        // A condition that lost its race has nothing left to end.
        let lost = self.stands.race() && of(&history, "SelectionResolved").iter()
            .any(|event| event["payload"]["selection_group_base_sequence"] == self.base && event["payload"]["member_key"] != "a");
        for member in self.members.iter().filter(|member| member.kind == "condition") {
            let (opened, ended) = condition(&history, member.name);
            let open = ended.is_none() && !limit_passed(&history, member.name) && !(lost && member.name == "a");
            if open && inputs(&history) >= member.need {
                commands.push(resolve(&opened.unwrap()["payload"]["sequence"]));
            }
        }
        let goes_on = self.passed(&history);
        if goes_on {
            commands.push(json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))}));
        }
        self.complete(task, commands).await?;
        Ok(goes_on)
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
        if self.arrives == Arrives::ScopeCancellation && !self.earlier {
            commands.push(cancel.clone());
        }
        self.complete(&task, commands).await?;
        if self.earlier {
            self.signal().await;
            if self.arrives == Arrives::ScopeCancellation {
                let task = self.claim().await?;
                self.complete(&task, vec![cancel]).await?;
            } else if self.turn().await? {
                return Err("the workflow passes a wait that is false".to_owned());
            }
        }
        match self.arrives {
            Arrives::Cancellation | Arrives::ScopeCancellation => return self.cancelled().await,
            Arrives::Signal | Arrives::Update => self.input(self.arrives).await,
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
                self.turn().await?;
                self.step_ends().await;
            }
            (All, Arrives::Signal | Arrives::Update) => {
                self.turn().await?;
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

    async fn cancelled(&mut self) -> Cell {
        let scope_request = self.arrives == Arrives::ScopeCancellation;
        if !scope_request {
            let (status, body) = request(self.app, "POST", &format!("/api/workflows/{}/cancel", self.workflow),
                json!({"reason": "stop", "cleanup_timeout_seconds": 300})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        }
        let task = self.claim().await?;
        let history = task["history_events"].clone();
        // The boundary is the group or the lone wait.
        let race = self.stands.race();
        let opened = |name| condition(&history, name).0.and_then(|opened| opened["payload"]["sequence"].as_i64());
        let mut at = match self.stands {
            _ if race => json!({"sequence": self.base, "call_kind": "parallel", "sequence_span": 2}),
            All | AllWithStep => json!({"sequence": self.base, "call_kind": "parallel", "sequence_span": 2}),
            Nested => json!({"sequence": self.base, "call_kind": "parallel", "sequence_span": 3}),
            _ => json!({"sequence": opened("a").unwrap_or(self.base), "call_kind": self.members[0].kind}),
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
        let decided = of(&history, "SelectionResolved").iter().any(|event| event["payload"]["selection_group_base_sequence"] == self.base);
        if of(&history, event).len() != 1 || decided {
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
                let opened = of(&history, "ConditionWaitOpened").iter().filter(|event| event["payload"]["condition_key"] == member.name).count();
                let limits = of(&history, "TimerScheduled").iter().filter(|event| event["payload"]["timer_kind"] == "condition_timeout"
                    && event["payload"]["condition_wait_id"] == condition(&history, member.name).0.unwrap()["payload"]["condition_wait_id"]).count();
                if (opened, limits) != (1, usize::from(member.limited)) {
                    return wrong(format!("condition {} opens {opened} times with {limits} limits", member.name));
                }
                let ended = condition(&history, member.name).1.map(|event| event["event_type"].as_str().unwrap());
                // The limit's reason is its `TimerFired`.
                let limit = member.name == "a" && self.arrives == Arrives::Limit;
                if limit != limit_passed(&history, member.name) {
                    return wrong(format!("condition {} has no limit that passed", member.name));
                }
                let expected = if inputs(&history) >= member.need && !(step_wins && member.name == "a") {
                    Some("ConditionWaitSatisfied")
                } else {
                    None
                };
                if ended != expected {
                    return wrong(format!("condition {} ends with {ended:?}, not {expected:?}", member.name));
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

const COLUMNS: [Arrives; 8] = [Arrives::Signal, Arrives::Update, Arrives::Cancellation, Arrives::ScopeCancellation,
    Arrives::Timer, Arrives::Child, Arrives::Activity, Arrives::Limit];

async fn row(stands: Stands) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let mut wrong = Vec::new();
    for earlier in [false, true] {
        // A wait for a named signal has no condition to leave open.
        if earlier && stands.signal() {
            continue;
        }
        for arrives in COLUMNS.into_iter().filter(|arrives| stands.takes(*arrives)) {
            let mut case = Case::new(&app, &database, &format!("{stands:?}-{earlier}-{arrives:?}"), stands, earlier, arrives).await;
            let outcome = case.run().await;
            if outcome.is_err() {
                wrong.push(format!("{stands:?}, earlier={earlier}, {arrives:?}: {outcome:?}\n    {}\n    {}",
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
/// its condition true. The first outcome in history stays the winner. The
/// Server takes the task back, and the next try goes on with the child. An
/// answer in the refused completion isn't recorded; the next try gives it. A
/// local activity that finished before the condition is recorded, one behind
/// it isn't: there the workflow went the other way.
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
        case.input(input).await;
        let held = case.claim().await.unwrap();
        case.step_ends().await;
        let mut charge = local_activity_errors::local("charge", "x");
        charge["message"] = json!("no");
        let mut behind = local_activity_errors::local("behind", "x");
        behind["activity_type"] = json!("behind");
        let opened = condition(&held["history_events"], "a").0.unwrap()["payload"]["sequence"].clone();
        let refused = case.complete(&held, vec![charge, resolve(&opened), behind]).await.unwrap_err();
        assert!(refused.contains("409 \"condition_wait_ended\""), "{input:?}: {refused}");
        assert!(of(&case.history().await, "UpdateCompleted").is_empty());
        let kept = case.history().await;
        assert_eq!(of(&kept, "ActivityFailed").len(), 1, "{input:?}: {kept}");
        assert_ne!(of(&kept, "ActivityFailed")[0]["payload"]["activity_type"], "behind", "{input:?}: {kept}");
        assert_eq!(case.goes_on().await, Ok(()), "{input:?}: {}\n{}", case.log.join("; "), names(&case.history().await));
        assert_eq!(of(&case.history().await, "UpdateCompleted").len(), usize::from(input == Arrives::Update));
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
        for input in [Arrives::Signal, Arrives::Update] {
            let label = format!("{step:?}-{input:?}");
            let mut case = Case::new(&app, &database, &format!("completed-{label}"), AllWithStep, false, step).await;
            let first = case.claim().await.unwrap();
            case.complete(&first, vec![case.command(0), case.command(1)]).await.unwrap();
            case.input(input).await;
            let held = case.claim().await.unwrap();
            case.step_ends().await;
            let answered = case.answer(&held).await;
            assert_eq!(answered, Ok(false), "{label}");
            if let Err(reason) = case.goes_on().await {
                wrong.push(format!("{label}: {reason}: {}\n{}", case.log.join("; "), names(&case.history().await)));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    runtime.close().await;
    database.remove().await;
}

/// A worker names a wait that is open, once, and in a race one member.
/// Anything else records nothing.
#[tokio::test]
async fn only_an_open_condition_ends_and_only_once() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let mut case = Case::new(&app, &database, "refused", Older, false, Arrives::Limit).await;
    let first = case.claim().await.unwrap();
    case.complete(&first, vec![case.command(0), case.command(1)]).await.unwrap();
    case.signal().await;
    let task = case.claim().await.unwrap();
    let history = case.history().await;
    let one = || resolve(&json!(1));
    for (commands, reason, what) in [
        (vec![resolve(&json!(9))], "409 \"condition_wait_not_open\"", "an unknown wait"),
        (vec![one(), one()], "409 \"condition_wait_not_open\"", "the same wait twice"),
    ] {
        let refused = case.complete(&task, commands).await.unwrap_err();
        assert!(refused.contains(reason), "{what}: {refused}");
        assert_eq!(case.history().await, history, "{what}");
    }
    // The same signal can end both waits.
    case.complete(&task, vec![one(), resolve(&json!(2))]).await.unwrap();
    let ended = case.history().await;
    let satisfied = of(&ended, "ConditionWaitSatisfied");
    assert_eq!(satisfied.iter().map(|event| &event["payload"]["sequence"]).collect::<Vec<_>>(), [&json!(1), &json!(2)], "{ended}");
    // What the worker had: the history it claimed, and the time of its claim.
    let last = task["history_events"].as_array().unwrap().last().unwrap();
    assert_eq!(satisfied[0]["payload"]["history_sequence"], last["sequence"]);
    assert_eq!(satisfied[0]["payload"]["resolved_at"], task["started_at"]);
    // The time limit of the first is over with it.
    assert_eq!(of(&ended, "TimerCancelled").len(), 1, "{ended}");

    // This one stops there although nothing is open any more, so it gets one
    // more task (Server #2225). It records nothing in it, and no other comes.
    let next = case.claim().await.unwrap();
    case.complete(&next, vec![]).await.unwrap();
    case.no_task().await.unwrap();
    runtime.close().await;
    database.remove().await;
}

/// The time limit of a condition passes while a worker holds the task of an
/// activity, and that worker finds the condition true. The limit came first,
/// so the worker gets its task again with the limit in its history.
#[tokio::test]
async fn a_limit_that_passes_meanwhile_ends_the_wait() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let mut case = Case::new(&app, &database, "limit-meanwhile", AllWithStep, false, Arrives::Activity).await;
    case.members[0].limited = true;
    let first = case.claim().await.unwrap();
    case.complete(&first, vec![case.command(0), case.command(1),
        json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))})]).await.unwrap();
    case.activity_ends().await;
    case.activity_ends().await;
    let held = case.claim().await.unwrap();
    case.fire(1).await;
    let history = case.history().await;
    let refused = case.complete(&held, vec![resolve(&json!(1))]).await.unwrap_err();
    assert!(refused.contains("409 \"condition_wait_ended\""), "{refused}");
    assert_eq!(case.history().await, history);
    let again = case.claim().await.unwrap();
    assert!(limit_passed(&again["history_events"], "a"), "{again}");
    runtime.close().await;
    database.remove().await;
}

/// A condition that is true when the workflow reaches it opens and ends in one
/// completion. It gets no time limit, and in a race it wins.
#[tokio::test]
async fn a_condition_already_true_ends_where_it_opens() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for stands in [Alone, Race] {
        let mut case = Case::new(&app, &database, &format!("already-{stands:?}"), stands, false, Arrives::Limit).await;
        let first = case.claim().await.unwrap();
        let mut commands: Vec<_> = (0..case.members.len()).map(|index| case.command(index)).collect();
        commands.push(resolve(&json!(commands.len())));
        commands.push(json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))}));
        case.complete(&first, commands).await.unwrap();
        case.no_task().await.unwrap();
        let history = case.history().await;
        let limits = of(&history, "TimerScheduled").iter().filter(|event| event["payload"]["timer_kind"] == "condition_timeout").count();
        assert_eq!((limits, of(&history, "ConditionWaitSatisfied").len(), of(&history, "ActivityScheduled").len()), (0, 1, 1), "{}", names(&history));
        let winners: Vec<_> = of(&history, "SelectionResolved").iter().map(|event| event["payload"]["member_key"].clone()).collect();
        assert_eq!(winners, vec![json!("a"); usize::from(stands == Race)], "{}", names(&history));
    }
    runtime.close().await;
    database.remove().await;
}

/// An input that arrived before the time limit counts, also when its worker
/// answers after it.
#[tokio::test]
async fn an_input_from_before_the_limit_ends_the_wait_after_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for input in [Arrives::Signal, Arrives::Update] {
        for met in [true, false] {
            let label = format!("{input:?}-{met}");
            let mut case = Case::new(&app, &database, &format!("late-{label}"), Alone, false, input).await;
            case.members[0].limited = true;
            case.members[0].need = if met { 1 } else { 2 };
            let first = case.claim().await.unwrap();
            let mut command = case.command(0);
            command["timeout_seconds"] = json!(1);
            case.complete(&first, vec![command]).await.unwrap();
            case.input(input).await;
            let held = case.claim().await.unwrap();
            tokio::time::sleep(Duration::from_millis(1300)).await;
            assert!(of(&case.history().await, "TimerFired").is_empty(), "{label}");
            assert_eq!(case.answer(&held).await, Ok(met), "{label}: {}", case.log.join("; "));
            let history = case.history().await;
            assert_eq!((of(&history, "ConditionWaitSatisfied").len(), of(&history, "TimerFired").len()),
                (usize::from(met), usize::from(!met)), "{label}: {}", names(&history));
            let _ = request(&app, "POST", &format!("/api/workflows/{}/terminate", case.workflow), json!({})).await;
        }
    }
    runtime.close().await;
    database.remove().await;
}

/// A run that ends in the completion that closes a group leaves no task, also
/// when the group's last other member ended while the worker had its task.
#[tokio::test]
async fn a_run_that_ends_with_its_condition_leaves_no_task() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for (kind, ending) in [
        ("complete", json!({"type": "complete_workflow", "result": envelope(Payload::Null)})),
        ("fail", json!({"type": "fail_workflow", "message": "stop"})),
        ("continue", json!({"type": "continue_as_new", "arguments": envelope(Payload::Array(vec![]))})),
    ] {
        let mut case = Case::new(&app, &database, &format!("ends-{kind}"), AllWithStep, false, Arrives::Activity).await;
        let first = case.claim().await.unwrap();
        case.complete(&first, vec![case.command(0), case.command(1)]).await.unwrap();
        case.signal().await;
        let held = case.claim().await.unwrap();
        case.step_ends().await;
        case.complete(&held, vec![resolve(&json!(1)), ending]).await.unwrap();
        // Continuing opens a task for the new run only.
        let task = poll_queue(&app, "w", "test", "workflow").await;
        assert_eq!(task.is_object(), kind == "continue", "{kind}: {task}");
        assert_ne!(task["run_id"], case.run["run_id"], "{kind}");
        let _ = request(&app, "POST", &format!("/api/workflows/{}/terminate", case.workflow), json!({})).await;
    }
    runtime.close().await;
    database.remove().await;
}

/// A signal made the condition true, and then the run's cancellation is
/// requested before a worker answers. The wait is over, so the workflow goes on
/// and meets the cancellation at its next wait.
#[tokio::test]
async fn a_condition_met_before_a_cancellation_request_ends_its_wait() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for stands in [Alone, Older, Race] {
        let label = format!("{stands:?}");
        let mut case = Case::new(&app, &database, &format!("requested-{label}"), stands, false, Arrives::Signal).await;
        let first = case.claim().await.unwrap();
        case.complete(&first, (0..case.members.len()).map(|index| case.command(index)).collect()).await.unwrap();
        case.signal().await;
        let (status, body) = request(&app, "POST", &format!("/api/workflows/{}/cancel", case.workflow),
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
    runtime.close().await;
    database.remove().await;
}

/// The run's cancellation is requested while a worker has a task that was
/// handed out before. The worker answers that it still waits, and gets another
/// task with the request. Once it was handed the request, it can wait on
/// inside a shielded scope: no further task comes.
#[tokio::test]
async fn a_cancellation_requested_during_a_task_that_waits_on_gets_its_own() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let waits_on = json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "still waiting"}});
    for stands in [Alone, Race, AllWithStep] {
        let label = format!("{stands:?}");
        let mut case = Case::new(&app, &database, &format!("late-request-{label}"), stands, false, Arrives::Signal).await;
        let first = case.claim().await.unwrap();
        case.complete(&first, (0..case.members.len()).map(|index| case.command(index)).collect()).await.unwrap();
        case.signal().await;
        let held = case.claim().await.unwrap();
        assert!(held["cancellation_request"].is_null(), "{label}: {held}");
        let (status, body) = request(&app, "POST", &format!("/api/workflows/{}/cancel", case.workflow),
            json!({"reason": "stop", "cleanup_timeout_seconds": 300})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let (status, body) = worker_call(&app, &held, "fail", waits_on.clone()).await;
        assert_eq!((status, &body["outcome"]), (StatusCode::OK, &json!("waiting_for_history")), "{label}: {body}");
        assert!(body["next_task_id"].is_string(), "{label}: {body}");
        let task = case.claim().await.unwrap();
        assert!(task["cancellation_request"].is_object(), "{label}: {task}");
        let (status, body) = worker_call(&app, &task, "fail", waits_on.clone()).await;
        assert_eq!((status, &body["outcome"]), (StatusCode::OK, &json!("waiting_for_history")), "{label}: {body}");
        assert_eq!(case.no_task().await, Ok(()), "{label}");
        let (status, body) = request(&app, "POST", &format!("/api/workflows/{}/terminate", case.workflow), json!({"reason": "seen"})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    runtime.close().await;
    database.remove().await;
}

/// What Server 3.76.0 leaves after a signal that leaves condition `a` false:
/// its wait has ended, and the workflow has opened it again at `sequence` with
/// the time that remained. Returns the ID of the first wait.
async fn reopened_by_3_76_0(case: &Case<'_>, sequence: i64) -> Value {
    let run = case.run["run_id"].as_str().unwrap();
    let history = case.history().await;
    let opened = of(&history, "ConditionWaitOpened").into_iter().find(|event| event["payload"]["condition_key"] == "a").unwrap();
    let wait = opened["payload"]["condition_wait_id"].as_str().unwrap();
    let limit = of(&history, "TimerScheduled").into_iter().find(|event| event["payload"]["condition_wait_id"] == wait).unwrap();
    let timer = limit["payload"]["timer_id"].as_str().unwrap();
    let (next_wait, next_timer) = (format!("W{}", &wait[1..]), format!("T{}", &timer[1..]));
    let execute = async |sql: String| case.database.execute(sqlx::AssertSqlSafe(sql)).await;
    let text = |payload: &Value| payload.to_string().replace('\'', "''");
    let occurrence = |event: &Value| {
        let mut payload = event["payload"].clone();
        payload["condition_wait_occurrence_id"] = json!("php:condition-wait:0");
        payload
    };
    let again = |mut payload: Value| {
        payload["sequence"] = json!(sequence);
        payload["condition_wait_id"] = json!(next_wait);
        if payload["timer_id"].is_string() {
            payload["timer_id"] = json!(next_timer);
        }
        payload
    };
    let (opened, limit) = (occurrence(opened), occurrence(limit));
    for (kind, payload) in [("ConditionWaitOpened", &opened), ("TimerScheduled", &limit)] {
        execute(format!("UPDATE workflow_history_events SET payload='{}' WHERE id=(SELECT id FROM \
            (SELECT id FROM workflow_history_events WHERE workflow_run_id='{run}' AND event_type='{kind}' AND sequence={}) picked)",
            text(payload), history.as_array().unwrap().iter().find(|event| event["event_type"] == kind
                && event["payload"]["condition_wait_id"] == wait).unwrap()["sequence"])).await;
    }
    for (index, (kind, payload)) in [("ConditionWaitSatisfied", opened.clone()), ("TimerCancelled", limit.clone()),
        ("ConditionWaitOpened", again(opened)), ("TimerScheduled", again(limit))].into_iter().enumerate()
    {
        execute(format!("INSERT INTO workflow_history_events(id,workflow_run_id,sequence,event_type,payload,recorded_at,created_at,updated_at) \
            SELECT 'R{index}{}',id,last_history_sequence+1,'{kind}','{}',last_progress_at,last_progress_at,last_progress_at \
            FROM workflow_runs WHERE id='{run}'", &wait[2..], text(&payload))).await;
        execute(format!("UPDATE workflow_runs SET last_history_sequence=last_history_sequence+1 WHERE id='{run}'")).await;
    }
    execute(format!("INSERT INTO workflow_run_timers(id,workflow_run_id,sequence,status,delay_seconds,fire_at,created_at,updated_at) \
        SELECT '{next_timer}',workflow_run_id,{sequence},status,delay_seconds,fire_at,created_at,updated_at FROM workflow_run_timers WHERE id='{timer}'")).await;
    execute(format!("UPDATE workflow_run_timers SET status='cancelled' WHERE id='{timer}'")).await;
    let payload = if matches!(case.database, TestDatabase::Postgres { .. }) { "payload::text" } else { "payload" };
    let cast = if matches!(case.database, TestDatabase::Postgres { .. }) { "::json" } else { "" };
    // The first timer keeps its own task, which is cancelled.
    execute(format!("INSERT INTO workflow_tasks(id,workflow_run_id,namespace,queue,connection,task_type,status,payload,available_at,created_at,updated_at) \
        SELECT 'K{}',workflow_run_id,namespace,queue,connection,task_type,'cancelled',payload,available_at,created_at,updated_at FROM workflow_tasks \
        WHERE workflow_run_id='{run}' AND task_type='timer' AND status='ready' AND {payload} LIKE '%{timer}%'", &timer[1..])).await;
    execute(format!("UPDATE workflow_tasks SET payload=REPLACE(REPLACE({payload},'{timer}','{next_timer}'),'{wait}','{next_wait}'){cast} \
        WHERE workflow_run_id='{run}' AND task_type='timer' AND status='ready' AND {payload} LIKE '%{timer}%'")).await;
    execute(format!("UPDATE workflow_run_waits SET wait_id='{next_wait}',sequence={sequence},resume_source_id='{next_timer}' \
        WHERE workflow_run_id='{run}' AND wait_id='{wait}'")).await;
    json!(wait)
}

/// A run that 3.76.0 started goes on. Its open condition ends like any other,
/// and a race or a group knows it by its first place.
#[tokio::test]
async fn a_condition_that_3_76_0_opened_again_ends_like_any_other() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for (stands, step_ended) in [(Alone, false), (Race, false), (AllWithStep, false), (AllWithStep, true)] {
        for arrives in [Arrives::Signal, Arrives::Update, Arrives::Limit] {
            let mut case = Case::new(&app, &database, &format!("from-3-76-{stands:?}-{step_ended}-{arrives:?}"), stands, false, arrives).await;
            case.members.iter_mut().find(|member| member.name == "a").unwrap().limited = true;
            let first = case.claim().await.unwrap();
            let commands: Vec<_> = (0..case.members.len()).map(|index| case.command(index)).collect();
            let sequence = commands.len() as i64 + 1;
            case.complete(&first, commands).await.unwrap();
            if step_ended {
                case.step_ends().await;
            }
            case.signal().await;
            let unmet = case.claim().await.unwrap();
            case.complete(&unmet, Vec::new()).await.unwrap();
            let first_wait = reopened_by_3_76_0(&case, sequence).await;

            if arrives == Arrives::Limit { case.fire(sequence).await } else { case.input(arrives).await }
            let waits_for_step = stands == AllWithStep && !step_ended;
            let next = json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))});
            let mut commands = Vec::new();
            if arrives == Arrives::Update {
                let update = of(&case.history().await, "UpdateAccepted")[0]["payload"]["update_id"].clone();
                commands.push(json!({"type": "complete_update", "update_id": update, "result": envelope(Payload::Null)}));
            }
            if arrives != Arrives::Limit {
                commands.push(resolve(&json!(sequence)));
            }
            if !waits_for_step {
                commands.push(next.clone());
            }
            if !commands.is_empty() {
                let task = case.claim().await.unwrap();
                case.complete(&task, commands).await.unwrap();
            }
            if waits_for_step {
                case.no_task().await.unwrap();
                case.step_ends().await;
                let task = case.claim().await.unwrap();
                case.complete(&task, vec![next]).await.unwrap();
            }
            let history = case.history().await;
            let steps = of(&history, "ActivityScheduled").len() - usize::from(stands == AllWithStep);
            assert_eq!(steps, 1, "{}: {}", case.workflow, names(&history));
            let winners: Vec<_> = of(&history, "SelectionResolved").iter()
                .map(|event| (event["payload"]["member_key"].clone(), event["payload"]["operation_identity"].clone())).collect();
            assert_eq!(winners, vec![(json!("a"), first_wait); usize::from(stands == Race)], "{}: {history}", case.workflow);
            case.activity_ends().await;
            let last = case.claim().await.unwrap();
            case.complete(&last, vec![json!({"type": "complete_workflow", "result": envelope(Payload::Null)})]).await.unwrap();
        }
    }
    runtime.close().await;
    database.remove().await;
}

/// A group whose step has ended and whose condition 3.76.0 has opened again
/// behind the group. The group is still open, so the cancellation of its scope
/// or of the run is delivered at it and ends the wait.
#[tokio::test]
async fn a_cancellation_ends_a_group_whose_condition_3_76_0_opened_again() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for scoped in [true, false] {
        let mut case = Case::new(&app, &database, &format!("cancelled-from-3-76-{scoped}"), AllWithStep, false, Arrives::Activity).await;
        case.members[0].limited = true;
        let first = case.claim().await.unwrap();
        if scoped {
            let (status, opened) = worker_call(&app, &first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
            assert_eq!(status, StatusCode::OK, "{opened}");
            case.scope = opened["scope_id"].clone();
            case.base = 2;
        }
        case.complete(&first, vec![case.command(0), case.command(1)]).await.unwrap();
        case.step_ends().await;
        case.signal().await;
        let unmet = case.claim().await.unwrap();
        case.complete(&unmet, Vec::new()).await.unwrap();
        reopened_by_3_76_0(&case, case.base + 2).await;

        let mut at = json!({"sequence": case.base, "call_kind": "parallel", "sequence_span": 2});
        let routes: &[_] = if scoped {
            case.signal().await;
            let task = case.claim().await.unwrap();
            case.complete(&task, vec![json!({"type": "request_scope_cancellation", "scope_id": case.scope, "reason": "stop",
                "cleanup_timeout_seconds": 300})]).await.unwrap();
            at["scope_id"] = case.scope.clone();
            at["request_id"] = of(&case.history().await, "CancellationScopeRequested")[0]["payload"]["request_id"].clone();
            &[("cancellation-scopes/prepare", "prepared"), ("cancellation-scopes/deliver", "delivered")]
        } else {
            let (status, body) = request(&app, "POST", &format!("/api/workflows/{}/cancel", case.workflow),
                json!({"reason": "stop", "cleanup_timeout_seconds": 300})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            at["request_id"] = body["cancellation_request"]["request_id"].clone();
            &[("deliver-cancellation", "delivered")]
        };
        let task = case.claim().await.unwrap();
        for (route, done) in routes {
            let (status, body) = worker_call(&app, &task, route, at.clone()).await;
            assert_eq!((status, &body[done]), (StatusCode::OK, &json!(true)), "{body}");
        }
        // Its time limit went with it, and a cleanup step isn't its condition's.
        let refused = case.complete(&task, vec![resolve(&json!(case.base + 2))]).await.unwrap_err();
        assert!(refused.contains("409 \"condition_wait_"), "{refused}");
        let limits = of(&case.history().await, "TimerCancelled").iter().map(|event| event["payload"]["sequence"].clone()).collect::<Vec<_>>();
        assert_eq!(limits, [json!(case.base), json!(case.base + 2)], "{scoped}");
        case.complete(&task, vec![json!({"type": "complete_workflow", "result": envelope(Payload::Null)})]).await.unwrap();
        let (status, body) = request(&app, "GET", &format!("/api/workflows/{}", case.workflow), Value::Null).await;
        assert_eq!((status, &body["status"]), (StatusCode::OK, &json!(if scoped { "completed" } else { "cancelled" })), "{body}");
    }
    runtime.close().await;
    database.remove().await;
}

/// Delivers the cancellation of the run or, if one is open, of the scope.
async fn deliver(case: &mut Case<'_>, at: &mut Value) -> (Value, Value) {
    let task = case.claim().await.unwrap();
    let route = if case.scope.is_null() {
        at["request_id"] = task["cancellation_request"]["request_id"].clone();
        "deliver-cancellation"
    } else {
        at["scope_id"] = case.scope.clone();
        at["request_id"] = of(&task["history_events"], "CancellationScopeRequested")[0]["payload"]["request_id"].clone();
        let (_, body) = worker_call(case.app, &task, "cancellation-scopes/prepare", at.clone()).await;
        assert_eq!(body["prepared"], true, "{body}");
        "cancellation-scopes/deliver"
    };
    let (_, body) = worker_call(case.app, &task, route, at.clone()).await;
    (task, body)
}

/// The cancelled child workflow completes, or cleans up and ends cancelled.
async fn child_ends(app: &Router, completes: bool) {
    let child = poll_queue(app, "c", "children", "workflow").await;
    if !completes {
        let (status, body) = worker_call(app, &child, "deliver-cancellation", json!({"sequence": 1, "call_kind": "timer",
            "request_id": child["cancellation_request"]["request_id"]})).await;
        assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    }
    let end = json!({"type": "complete_workflow", "result": envelope(Payload::Null)});
    let (status, body) = worker_call(app, &child, "complete", json!({"commands": [end]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A child workflow that has to end first (`wait_cancellation_completed`)
/// holds the cancellation of its race or group. The other members end at once.
/// When the child has ended, however it did, the workflow gets its task, the
/// cancellation is delivered, and nothing wins the race.
#[tokio::test]
async fn a_child_holds_the_cancellation_of_its_group_until_it_ends() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for (stands, scoped) in [(Race, false), (AllWithStep, false), (ScopeRace, true)] {
        for completes in [true, false] {
            let mut case = Case::new(&app, &database, &format!("held-{stands:?}-{completes}"), stands, false, Arrives::Child).await;
            for member in &mut case.members {
                member.limited = member.name == "a";
            }
            let first = case.claim().await.unwrap();
            if scoped {
                let (status, opened) = worker_call(&app, &first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
                assert_eq!(status, StatusCode::OK, "{opened}");
                case.scope = opened["scope_id"].clone();
            }
            let mut commands: Vec<_> = (0..case.members.len()).map(|index| case.command(index)).collect();
            for command in commands.iter_mut().filter(|command| command["type"] == "start_child_workflow") {
                command["cancellation_policy"] = json!("wait_cancellation_completed");
            }
            case.complete(&first, commands).await.unwrap();
            let (status, body) = request(&app, "POST", &format!("/api/workflows/{}/cancel", case.workflow),
                json!({"reason": "stop", "cleanup_timeout_seconds": 300})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let mut at = json!({"sequence": case.base, "call_kind": "parallel", "sequence_span": 2});
            let (task, held) = deliver(&mut case, &mut at).await;
            assert_eq!((&held["delivered"], &held["claim_released"]), (&json!(false), &json!(!scoped)), "{}: {held}", case.workflow);
            if scoped {
                case.complete(&task, Vec::new()).await.unwrap();
            }
            assert_eq!(case.no_task().await, Ok(()), "{}", case.workflow);

            child_ends(&app, completes).await;
            let (task, delivered) = deliver(&mut case, &mut at).await;
            assert_eq!(delivered["delivered"], true, "{}: {delivered}", case.workflow);
            let body = case.complete(&task, vec![json!({"type": "complete_workflow", "result": envelope(Payload::Null)})]).await.unwrap();
            assert_eq!(body["run_status"], "cancelled", "{body}");
            let history = case.history().await;
            assert!(of(&history, "SelectionResolved").is_empty(), "{}: {}", case.workflow, names(&history));
        }
    }
    runtime.close().await;
    database.remove().await;
}

/// An activity and a child workflow in one group both hold the cancellation.
/// The first one that stops brings a task, whose delivery the other one holds.
#[tokio::test]
async fn an_activity_and_a_child_hold_the_cancellation_of_their_group_until_both_end() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for scoped in [false, true] {
        for child_first in [false, true] {
            let mut case = Case::new(&app, &database, &format!("both-{scoped}-{child_first}"), AllWithStep, false, Arrives::Child).await;
            case.members[0].kind = "activity";
            let first = case.claim().await.unwrap();
            if scoped {
                let (status, opened) = worker_call(&app, &first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
                assert_eq!(status, StatusCode::OK, "{opened}");
                case.scope = opened["scope_id"].clone();
                case.base = 2;
            }
            let mut commands = vec![case.command(0), case.command(1)];
            for command in &mut commands {
                command["cancellation_policy"] = json!("wait_cancellation_completed");
            }
            commands[0]["start_to_close_timeout"] = json!(300);
            case.complete(&first, commands).await.unwrap();
            let activity = poll_queue(&app, "w", "test", "activity").await;
            let (status, body) = request(&app, "POST", &format!("/api/workflows/{}/cancel", case.workflow),
                json!({"reason": "stop", "cleanup_timeout_seconds": 300})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");

            let mut at = json!({"sequence": case.base, "call_kind": "parallel", "sequence_span": 2});
            for ended in 0..3 {
                // An activity in a scope wakes the workflow only when nothing
                // else holds the scope: the child does, so no task comes yet.
                if !(ended == 1 && scoped && !child_first) {
                    let (task, body) = deliver(&mut case, &mut at).await;
                    assert_eq!(body["delivered"], ended == 2, "{} after {ended}: {body}", case.workflow);
                    if ended == 2 {
                        let body = case.complete(&task, vec![json!({"type": "complete_workflow", "result": envelope(Payload::Null)})]).await.unwrap();
                        assert_eq!(body["run_status"], "cancelled", "{body}");
                        break;
                    }
                    if scoped {
                        case.complete(&task, Vec::new()).await.unwrap();
                    }
                }
                assert_eq!(case.no_task().await, Ok(()), "{} after {ended}", case.workflow);
                if child_first == (ended == 0) {
                    child_ends(&app, false).await;
                } else {
                    let (status, body) = activity_cancellation_ack::acknowledge(&app, &activity["task_id"], &activity["activity_attempt_id"],
                        &activity["lease_owner"], &at["request_id"]).await;
                    assert_eq!((status, &body["acknowledged"]), (StatusCode::OK, &json!(true)), "{}: {body}", case.workflow);
                }
            }
            let history = case.history().await;
            assert_eq!((of(&history, "ActivityCancelled").len(), of(&history, "ChildRunCancelled").len()), (1, 1), "{}: {}", case.workflow, names(&history));
        }
    }
    runtime.close().await;
    database.remove().await;
}

/// A workflow starts two races in one task, and their conditions come true in
/// it. Both are decided there, and it cancels both losers, whose IDs only the
/// Server knows so far. An ID that names another step is refused.
#[tokio::test]
async fn one_completion_starts_and_decides_two_races_and_cancels_their_losers() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let mut case = Case::new(&app, &database, "two-races", Race, false, Arrives::Signal).await;
    let task = case.claim().await.unwrap();
    let mut commands = Vec::new();
    for base in [1, 3] {
        case.base = base;
        commands.extend([case.command(0), case.command(1)]);
    }
    commands.push(json!({"type": "record_side_effect", "result": envelope(Payload::Null)}));
    for base in [1, 3] {
        commands.push(resolve(&json!(base + 1)));
        commands.push(json!({"type": "cancel_selection_operation", "selection_group_id": format!("select-calls:{base}:2"), "member_key": "step",
            "member_index": 0, "member_base_sequence": base, "member_size": 1, "operation_kind": "timer"}));
    }
    let mut wrong = commands.clone();
    wrong.last_mut().unwrap()["operation_identity"] = json!("another");
    let refused = case.complete(&task, wrong).await.unwrap_err();
    assert!(refused.contains("409 \"selection_cancellation_member_mismatch\""), "{refused}");
    commands.push(json!({"type": "complete_workflow", "result": envelope(Payload::Null)}));
    let body = case.complete(&task, commands).await.unwrap();
    assert_eq!(body["run_status"], "completed", "{body}");
    let history = case.history().await;
    let timers: Vec<_> = of(&history, "TimerScheduled").iter().map(|event| event["payload"]["timer_id"].clone()).collect();
    let cancelled: Vec<_> = of(&history, "SelectionOperationCancelled").iter().map(|event| event["payload"]["operation_identity"].clone()).collect();
    assert_eq!((timers.len(), &cancelled), (2, &timers), "{}", names(&history));
    let winners: Vec<_> = of(&history, "SelectionResolved").iter().map(|event| event["payload"]["member_key"].clone()).collect();
    assert_eq!(winners, [json!("a"), json!("a")], "{}", names(&history));
    runtime.close().await;
    database.remove().await;
}
