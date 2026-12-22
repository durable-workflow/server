use super::selections::{child_and_signal_selection, selection_pair};
use super::*;

// Server #1808: a two-member selection may also race a timer against a
// child, a group of children or a condition wait. Advertised in
// `selection_member_pairs`.

const PARENT: &str = "pair-parent";
const CHILD: &str = "pair-child";

async fn pair_app(database: &TestDatabase) -> (Runtime, Router) {
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, PARENT, json!(["echo"]), json!([])).await;
    register(&app, CHILD, json!(["selection-child"]), json!([])).await;
    (runtime, app)
}

fn child_command() -> Value {
    child_and_signal_selection()[0].clone()
}

fn timer_command(delay: i64) -> Value {
    json!({"type": "start_timer", "delay_seconds": delay})
}

fn events_of(history: &Value, kind: &str) -> Vec<Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).cloned().collect()
}

async fn wait_for(app: &Router, started: &Value, kind: &str) -> Value {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let history = run_history(app, &started["workflow_id"], &started["run_id"]).await;
        if !events_of(&history, kind).is_empty() {
            return history;
        }
        assert!(tokio::time::Instant::now() < deadline, "no {kind}: {history}");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

async fn complete_child(app: &Router) -> Value {
    let child = poll(app, CHILD, "workflow").await;
    assert!(child.is_object(), "the child is runnable");
    let (status, body) = finish_task(app, &child, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(7))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    child
}

/// The losing timer's `cancel_selection_operation`, from its `TimerScheduled`.
fn cancel_timer(history: &Value) -> Value {
    let timer = &events_of(history, "TimerScheduled")[0]["payload"];
    json!({"type": "cancel_selection_operation", "selection_group_id": timer["parallel_group_id"],
        "member_key": timer["selection_member_key"], "member_index": timer["selection_member_index"],
        "member_base_sequence": timer["selection_member_base_sequence"], "member_size": 1,
        "operation_kind": "timer", "operation_identity": timer["timer_id"]})
}

/// A group of two children at member 0 and a timer at member 1, as
/// `select([all([child, child]), timer])` authors it.
fn group_and_timer(delay: i64) -> Value {
    let member = |offset: i64, key: &str, index: i64, base: i64, size: i64, kind: &str| json!({
        "parallel_group_id": "select-calls:1:3", "parallel_group_kind": "mixed", "parallel_group_mode": "select",
        "parallel_group_base_sequence": 1, "parallel_group_size": 3, "parallel_group_index": offset,
        "selection_member_key": key, "selection_member_index": index, "selection_member_base_sequence": base,
        "selection_member_size": size, "selection_member_kind": kind});
    let mut commands: Vec<Value> = (0..2).map(|offset| {
        let mut child = json!({"parallel_group_id": "parallel-children:1:2", "parallel_group_kind": "child",
            "parallel_group_base_sequence": 1, "parallel_group_size": 2, "parallel_group_index": offset});
        child["parallel_group_path"] = json!([member(offset, "children", 0, 1, 2, "group"), child.clone()]);
        child["type"] = json!("start_child_workflow");
        child["workflow_type"] = json!("selection-child");
        child["payload_codec"] = json!("avro");
        child["arguments"] = envelope(Payload::Array(vec![Payload::Long(offset)]));
        child
    }).collect();
    let mut timer = member(2, "delay", 1, 3, 1, "timer");
    timer["parallel_group_path"] = json!([timer.clone()]);
    timer["type"] = json!("start_timer");
    timer["delay_seconds"] = json!(delay);
    commands.push(timer);
    json!(commands)
}

fn condition_command(ordered: bool) -> Value {
    let mut condition = json!({"type": "open_condition_wait", "condition_wait_occurrence_id": "approval:0",
        "condition_key": "approval", "condition_definition_fingerprint": "approval-v1"});
    if ordered {
        // Receipt order needs an occurrence deadline; this one never fires.
        condition["condition_wait_input_order"] = json!("durable_receipt_order");
        condition["timeout_seconds"] = json!(240);
        condition["deadline_policy"] = json!("occurrence");
        condition["condition_wait_timeout_budget_seconds"] = json!(240);
    }
    condition
}

#[tokio::test]
async fn the_new_pairs_are_advertised_and_other_pairs_stay_refused() {
    let database = TestDatabase::new().await;
    let (runtime, app) = pair_app(&database).await;
    let (status, registered) = request(&app, "POST", "/api/worker/register", json!({"worker_id": "pair-reader",
        "task_queue": "test", "runtime": "go", "supported_workflow_types": ["echo"], "supported_activity_types": []})).await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    let pairs = json!([["activity", "timer"], ["child", "signal"], ["child", "condition"], ["group", "signal"],
        ["group", "condition"], ["signal", "signal"], ["child", "timer"], ["group", "timer"], ["timer", "condition"]]);
    assert_eq!(registered["server_capabilities"]["selection_member_pairs"], pairs, "{registered}");
    assert_eq!(registered["server_capabilities"]["activity_timer_selection"], 1);
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["worker_protocol"]["server_capabilities"]["selection_member_pairs"], pairs, "{info}");

    // A pair outside the list is still refused, and records nothing.
    let started = start(&app, "pair-refused").await;
    let task = poll(&app, PARENT, "workflow").await;
    let prefix = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let activity = json!({"type": "schedule_activity", "activity_type": "echo_activity", "arguments": envelope(Payload::Array(vec![]))});
    for pair in [
        selection_pair(1, "mixed", [(activity.clone(), "work", "activity"), (condition_command(false), "approval", "condition")]),
        selection_pair(1, "mixed", [(timer_command(5), "short", "timer"), (timer_command(9), "long", "timer")]),
        selection_pair(1, "mixed", [(activity, "work", "activity"), (child_command(), "child", "child")]),
    ] {
        let (status, body) = finish_task(&app, &task, pair).await;
        assert_eq!((status, body["reason"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("development_selection_shape_unqualified")), "{body}");
        assert_eq!(run_history(&app, &started["workflow_id"], &started["run_id"]).await, prefix);
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_timer_can_win_a_selection_while_the_child_keeps_running() {
    let database = TestDatabase::new().await;
    let (runtime, app) = pair_app(&database).await;
    let started = start(&app, "timer-beats-child").await;
    let task = poll(&app, PARENT, "workflow").await;
    let (status, body) = finish_task(&app, &task,
        selection_pair(1, "mixed", [(child_command(), "child", "child"), (timer_command(1), "delay", "timer")])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = wait_for(&app, &started, "SelectionResolved").await;
    let winner = &events_of(&history, "SelectionResolved")[0]["payload"];
    assert_eq!((winner["operation_kind"].clone(), winner["resolution_event_type"].clone(), winner["member_index"].clone()),
        (json!("timer"), json!("TimerFired"), json!(1)), "{winner}");
    let resumed = poll(&app, PARENT, "workflow").await;
    assert_eq!(resumed["run_id"], started["run_id"], "{resumed}");

    // The losing child still runs and closes; the winner stays the timer.
    complete_child(&app).await;
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(events_of(&history, "SelectionResolved").len(), 1, "{history}");
    assert_eq!(events_of(&history, "ChildRunCompleted").len(), 1, "{history}");
    let (status, body) = finish_task(&app, &resumed, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_child_can_win_a_selection_and_cancel_the_losing_timer() {
    let database = TestDatabase::new().await;
    let (runtime, app) = pair_app(&database).await;
    let started = start(&app, "child-beats-timer").await;
    let task = poll(&app, PARENT, "workflow").await;
    let (status, body) = finish_task(&app, &task,
        selection_pair(1, "mixed", [(child_command(), "child", "child"), (timer_command(3600), "delay", "timer")])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let child = complete_child(&app).await;
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let winner = &events_of(&history, "SelectionResolved")[0]["payload"];
    assert_eq!((winner["operation_kind"].clone(), winner["operation_identity"].clone()), (json!("child"), child["run_id"].clone()));
    let resumed = poll(&app, PARENT, "workflow").await;
    assert_eq!(resumed["run_id"], started["run_id"], "{resumed}");

    let (status, body) = finish_task(&app, &resumed, json!([cancel_timer(&history),
        {"type": "complete_workflow", "result": envelope(Payload::Long(7))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let receipt = &events_of(&history, "SelectionOperationCancelled")[0]["payload"];
    assert_eq!((receipt["operation_kind"].clone(), receipt["member_index"].clone()), (json!("timer"), json!(1)), "{receipt}");
    assert_eq!(events_of(&history, "TimerCancelled").len(), 1, "{history}");
    assert_eq!(events_of(&history, "WorkflowCompleted").len(), 1, "{history}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_child_group_can_win_a_selection_and_cancel_the_losing_timer() {
    let database = TestDatabase::new().await;
    let (runtime, app) = pair_app(&database).await;
    let started = start(&app, "group-beats-timer").await;
    let task = poll(&app, PARENT, "workflow").await;
    let (status, body) = finish_task(&app, &task, group_and_timer(3600)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    complete_child(&app).await;
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert!(events_of(&history, "SelectionResolved").is_empty(), "one child is not the group: {history}");
    complete_child(&app).await;
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let winner = &events_of(&history, "SelectionResolved")[0]["payload"];
    assert_eq!((winner["operation_kind"].clone(), winner["operation_identity"].clone(), winner["member_size"].clone()),
        (json!("group"), json!("group:1:2"), json!(2)), "{winner}");
    let resumed = poll(&app, PARENT, "workflow").await;

    // The loser's coordinates name the selection's third position.
    let mut wrong = cancel_timer(&history);
    wrong["member_base_sequence"] = json!(2);
    let (status, body) = finish_task(&app, &resumed, json!([wrong])).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("invalid_selection_cancellation")), "{body}");
    let (status, body) = finish_task(&app, &resumed, json!([cancel_timer(&history),
        {"type": "complete_workflow", "result": envelope(Payload::Long(7))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!((events_of(&history, "SelectionOperationCancelled").len(), events_of(&history, "TimerCancelled").len()), (1, 1), "{history}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_timer_can_win_a_selection_against_a_condition_wait() {
    let database = TestDatabase::new().await;
    let (runtime, app) = pair_app(&database).await;
    let started = start(&app, "timer-beats-condition").await;
    let task = poll(&app, PARENT, "workflow").await;
    let (status, body) = finish_task(&app, &task,
        selection_pair(1, "mixed", [(timer_command(1), "delay", "timer"), (condition_command(false), "approval", "condition")])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = wait_for(&app, &started, "SelectionResolved").await;
    let winner = &events_of(&history, "SelectionResolved")[0]["payload"];
    assert_eq!((winner["operation_kind"].clone(), winner["member_index"].clone()), (json!("timer"), json!(0)), "{winner}");
    let resumed = poll(&app, PARENT, "workflow").await;
    assert_eq!(resumed["run_id"], started["run_id"], "{resumed}");
    let (status, body) = finish_task(&app, &resumed, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

/// A receipt-ordered condition decides first: a timer that fires after an
/// input is only a candidate, and the condition wins if that input
/// satisfied it, or the timer wins if not.
#[tokio::test]
async fn an_ordered_condition_decides_before_a_racing_timer_wins() {
    for satisfied in [true, false] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap().with_ordered_condition_wait_authoring(true);
        let app = router(runtime.clone());
        let worker = "ordered-pair-worker";
        let (status, registered) = request(&app, "POST", "/api/worker/register", json!({"worker_id": worker, "task_queue": "test",
            "runtime": "rust", "supported_workflow_types": ["echo"], "supported_activity_types": [],
            "capabilities": ["condition_wait_input_order"],
            "workflow_command_contracts": {"echo": {"signals": ["approve"], "queries": [], "updates": []}}})).await;
        assert_eq!(status, StatusCode::CREATED, "{registered}");
        let workflow = if satisfied { "ordered-condition-beats-timer" } else { "timer-beats-ordered-condition" };
        let started = start(&app, workflow).await;
        let task = poll(&app, worker, "workflow").await;
        let (status, body) = finish_task(&app, &task,
            selection_pair(1, "mixed", [(timer_command(1), "delay", "timer"), (condition_command(true), "approval", "condition")])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, signal) = request(&app, "POST", &format!("/api/workflows/{workflow}/signal/approve"), json!([])).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{signal}");
        let history = wait_for(&app, &started, "TimerFired").await;
        assert!(events_of(&history, "SelectionResolved").is_empty(), "the timer is only a candidate: {history}");
        let fired = &events_of(&history, "TimerFired")[0];
        let candidate = &events_of(&history, "SelectionCandidateReady")[0]["payload"];
        assert_eq!((candidate["operation_kind"].clone(), candidate["resolution_event_sequence"].clone()),
            (json!("timer"), fired["sequence"].clone()), "{candidate}");
        let opened = &events_of(&history, "ConditionWaitOpened")[0]["payload"];

        // Workers may see the signal and the timer on one task or two.
        let mut resumed = poll(&app, worker, "workflow").await;
        let decision = if satisfied {
            json!({"type": "resolve_condition_wait", "condition_wait_id": opened["condition_wait_id"], "satisfied": true,
                "input_receipt_sequence": events_of(&history, "SignalReceived")[0]["sequence"]})
        } else {
            json!({"type": "resolve_condition_wait", "condition_wait_id": opened["condition_wait_id"], "satisfied": false,
                "competing_resolution_event_id": candidate["resolution_event_id"]})
        };
        let (mut status, mut body) = finish_task(&app, &resumed, json!([decision.clone()])).await;
        if status == StatusCode::CONFLICT && body["reason"] == "condition_wait_input_pending" {
            resumed = poll(&app, worker, "workflow").await;
            (status, body) = finish_task(&app, &resumed, json!([decision])).await;
        }
        assert_eq!(status, StatusCode::OK, "{body}");
        let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        let winner = &events_of(&history, "SelectionResolved");
        assert_eq!(winner.len(), 1, "{history}");
        let expected = if satisfied { ("condition", "ConditionWaitSatisfied") } else { ("timer", "TimerFired") };
        assert_eq!((winner[0]["payload"]["operation_kind"].clone(), winner[0]["payload"]["resolution_event_type"].clone()),
            (json!(expected.0), json!(expected.1)), "{history}");
        runtime.close().await;
        database.remove().await;
    }
}

/// The case #1808 names: a child in a cancellation scope races a timer in
/// the same scope. The scope's cancellation reaches both members and is
/// delivered at the selection's handle.
#[tokio::test]
async fn a_scoped_child_can_race_a_timer_and_the_scope_delivers_at_the_handle() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for (worker, workflows) in [(PARENT, json!(["echo"])), (CHILD, json!(["selection-child"]))] {
        let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": worker, "task_queue": "test",
            "runtime": "php", "supported_workflow_types": workflows, "supported_activity_types": [],
            "capabilities": ["cooperative_cancellation"]}), "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let call = async |task: &Value, route: &str, mut body: Value| {
        body["lease_owner"] = task["lease_owner"].clone();
        body["workflow_task_attempt"] = task["workflow_task_attempt"].clone();
        request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, "1.20").await
    };
    let claim = async || {
        let (status, body) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id": PARENT, "task_queue": "test", "timeout_seconds": 0}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["task"].clone()
    };
    let started = start(&app, "scoped-child-races-timer").await;
    let first = claim().await;
    let (status, opened) = call(&first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
    assert_eq!((status, &opened["opened"]), (StatusCode::OK, &json!(true)), "{opened}");
    let scope = opened["scope_id"].clone();
    let mut child = child_command();
    child["cancellation_policy"] = json!("try_cancel");
    let pair = selection_pair(2, "mixed", [(child, "child", "child"), (timer_command(3600), "delay", "timer")]);
    let mut commands = pair.as_array().unwrap().clone();
    for member in &mut commands {
        member["cancellation_scope_id"] = scope.clone();
    }
    commands.push(json!({"type": "request_scope_cancellation", "scope_id": scope, "reason": "race over"}));
    let (status, body) = call(&first, "complete", json!({"commands": commands})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let request = events_of(&history, "ScopeCancellationRequested")[0]["payload"]["request_id"].clone();

    let resume = claim().await;
    let at = json!({"scope_id": scope, "request_id": request, "sequence": 5, "call_kind": "selection_handle",
        "operation_sequence": 2, "operation_sequence_span": 2});
    let (status, prepared) = call(&resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let (status, delivered) = call(&resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert_eq!(delivered["timer_cancellations"][0]["fenced"], true, "{delivered}");
    assert_eq!((delivered["child_cancellations"][0]["policy"].clone(), delivered["child_cancellations"][0]["ready"].clone()),
        (json!("try_cancel"), json!(true)), "{delivered}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert!(events_of(&history, "SelectionResolved").is_empty(), "the fence picks no winner: {history}");
    let child_run = &events_of(&history, "ChildWorkflowScheduled")[0]["payload"];
    let child_history = run_history(&app, &child_run["child_workflow_instance_id"], &child_run["child_workflow_run_id"]).await;
    assert_eq!(events_of(&child_history, "CooperativeCancellationRequested").len(), 1, "{child_history}");
    runtime.close().await;
    database.remove().await;
}

/// A selection's loser that the workflow cancelled keeps that outcome when
/// its scope is cancelled later, and the delivery goes through (Server #2077).
#[tokio::test]
async fn a_scope_is_cancelled_after_its_selection_cancelled_the_loser() {
    for loser in ["timer", "activity"] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": PARENT, "task_queue": "test",
            "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
            "capabilities": ["cooperative_cancellation"]}), "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let call = async |task: &Value, route: &str, mut body: Value| {
            body["lease_owner"] = task["lease_owner"].clone();
            body["workflow_task_attempt"] = task["workflow_task_attempt"].clone();
            request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, "1.20").await
        };
        let claim = async |kind: &str| {
            let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/{kind}-tasks/poll"),
                json!({"worker_id": PARENT, "task_queue": "test", "timeout_seconds": 0}), "1.20").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["task"].clone()
        };
        let started = start(&app, "scope-after-selection").await;
        let first = claim("workflow").await;
        let (status, opened) = call(&first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
        assert_eq!(status, StatusCode::OK, "{opened}");
        let scope = opened["scope_id"].clone();
        let activity = json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))});
        let delay = if loser == "timer" { 3600 } else { 1 };
        let pair = selection_pair(2, "mixed", [(activity, "work", "activity"), (timer_command(delay), "delay", "timer")]);
        let mut commands = pair.as_array().unwrap().clone();
        for member in &mut commands {
            member["cancellation_scope_id"] = scope.clone();
        }
        let (status, body) = call(&first, "complete", json!({"commands": commands})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if loser == "timer" {
            let work = claim("activity").await;
            let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", work["task_id"].as_str().unwrap()),
                json!({"lease_owner": work["lease_owner"], "activity_attempt_id": work["activity_attempt_id"],
                    "result": envelope(Payload::Long(1))}), "1.20").await;
            assert_eq!(status, StatusCode::OK, "{body}");
        } else {
            wait_for(&app, &started, "TimerFired").await;
        }
        let history = wait_for(&app, &started, "SelectionResolved").await;
        let (scheduled, identity, cancelled) = if loser == "timer" {
            ("TimerScheduled", "timer_id", "TimerCancelled")
        } else {
            ("ActivityScheduled", "activity_execution_id", "ActivityCancelled")
        };
        let member = &events_of(&history, scheduled)[0]["payload"];
        let cancel = json!({"type": "cancel_selection_operation", "selection_group_id": member["parallel_group_id"],
            "member_key": member["selection_member_key"], "member_index": member["selection_member_index"],
            "member_base_sequence": member["selection_member_base_sequence"], "member_size": 1,
            "operation_kind": loser, "operation_identity": member[identity]});
        let resolved = claim("workflow").await;
        let (status, body) = call(&resolved, "complete", json!({"commands": [cancel,
            {"type": "start_timer", "delay_seconds": 600, "cancellation_scope_id": scope},
            {"type": "request_scope_cancellation", "scope_id": scope, "reason": "stop"}]})).await;
        assert_eq!(status, StatusCode::OK, "{loser}: {body}");
        let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        let request = events_of(&history, "ScopeCancellationRequested")[0]["payload"]["request_id"].clone();
        let resume = claim("workflow").await;
        let at = json!({"scope_id": scope, "request_id": request, "sequence": 4, "call_kind": "timer"});
        let (status, prepared) = call(&resume, "cancellation-scopes/prepare", at.clone()).await;
        assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{loser}: {prepared}");
        let (status, delivered) = call(&resume, "cancellation-scopes/deliver", at).await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{loser}: {delivered}");
        let field = if loser == "timer" { "timer_cancellations" } else { "activity_cancellations" };
        let receipt = delivered[field].as_array().unwrap().iter()
            .find(|receipt| receipt["sequence"] == if loser == "timer" { 3 } else { 2 }).unwrap_or_else(|| panic!("{loser}: {delivered}"));
        assert_eq!((&receipt["fenced"], &receipt["history_event_id"]), (&json!(false), &Value::Null), "{loser}: {delivered}");
        let after = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        let own = |history: &Value| events_of(history, cancelled).into_iter()
            .filter(|event| event["payload"]["sequence"] == receipt["sequence"]).collect::<Vec<_>>();
        assert_eq!((own(&after).len(), own(&after)), (1, own(&history)), "{loser}");
        runtime.close().await;
        database.remove().await;
    }
}
