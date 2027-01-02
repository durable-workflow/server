//! The explored scenarios. Each workflow script decides from the task's
//! history alone, as an SDK replays it, so any interleaving of the events
//! leads somewhere it can handle.

use super::*;
use harness::envelope;
use model::{ActivityRules, Event, Scenario, Step, Turn};
use std::sync::LazyLock;

pub(crate) static SCENARIOS: LazyLock<Vec<Scenario>> = LazyLock::new(|| {
    vec![
        Scenario {
            name: "signal-handler",
            summary: "a handler-only signal while the run waits on a long timer, over every declaration shape",
            workflow_type: "explore.handler",
            activity_types: &[],
            declarations: declaration_shapes(&["stop"]),
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }],
            script: signal_handler,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (48, 1200),
            walks: (3, 200),
        },
        Scenario {
            name: "activity-signal",
            summary: "an activity with one retry, a signal, failures, a timeout, a worker that registers again and lease expiry",
            workflow_type: "explore.activity",
            activity_types: &["act"],
            declarations: vec![("s".into(), json!({"signals": ["stop"]}))],
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }],
            script: activity_signal,
            activity: |_| ActivityRules { failures: 1, timeout: true, restart: true, cancellable: false, silent: false, unconfirmed: 0 },
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (64, 2600),
            walks: (3, 200),
        },
        Scenario {
            name: "update",
            summary: "an update before the first turn, while a task is leased or during a pending activity",
            workflow_type: "explore.update",
            activity_types: &["act"],
            declarations: vec![(
                "u".into(),
                json!({"updates": ["bump"], "update_validators": [],
                    "update_contracts": [{"name": "bump", "parameters": [{"name": "n", "type": "int"}]}]}),
            )],
            events: vec![Event::Start, Event::Update { name: "bump", value: 2 }],
            script: update,
            activity: |_| ActivityRules { failures: 1, timeout: false, restart: false, cancellable: false, silent: false, unconfirmed: 0 },
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (40, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "group-update",
            summary: "two timers awaited together in a scope, with an update before, between or after them",
            workflow_type: "explore.group",
            activity_types: &[],
            declarations: vec![(
                "u".into(),
                json!({"updates": ["bump"], "update_validators": [],
                    "update_contracts": [{"name": "bump", "parameters": [{"name": "n", "type": "int"}]}]}),
            )],
            events: vec![Event::Start, Event::Update { name: "bump", value: 2 }],
            script: group_update,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: false,
            replay_blocks: 0,
            opening: "",
            states: (48, 400),
            walks: (3, 200),
        },
        Scenario {
            name: "scope-cancel",
            summary: "a signal cancels a scope whose activity waits for its stop acknowledgement",
            workflow_type: "explore.scope",
            activity_types: &["long", "cleanup"],
            declarations: vec![("s".into(), json!({"signals": ["stop"]}))],
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }],
            script: scope_cancel,
            activity: |kind| match kind {
                "long" => ActivityRules { failures: 0, timeout: true, restart: false, cancellable: true, silent: false, unconfirmed: 0 },
                _ => ActivityRules::default(),
            },
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (48, 2500),
            walks: (3, 200),
        },
        Scenario {
            name: "scope-cancel-child",
            summary: "a run is cancelled while a scope waits for its child, which stops in time, later or not at all",
            workflow_type: "explore.scope-child",
            activity_types: &["cleanup"],
            declarations: vec![("s".into(), json!({"signals": []}))],
            events: vec![Event::Start, Event::Cancel],
            script: scope_cancel_child,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "register[s],start,poll-workflow,turn-step,turn-step,cancel,poll-workflow,turn-step,turn-step,turn-step",
            states: (48, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "terminate",
            summary: "terminate while an activity, a timer or a leased task is outstanding",
            workflow_type: "explore.closing",
            activity_types: &["act"],
            declarations: vec![("s".into(), json!({"signals": ["stop"]}))],
            events: vec![Event::Start, Event::Terminate],
            script: closing,
            activity: |_| ActivityRules { failures: 0, timeout: true, restart: true, cancellable: false, silent: false, unconfirmed: 0 },
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (56, 2000),
            walks: (3, 200),
        },
        Scenario {
            name: "timer-signal",
            summary: "a timer and a signal race to wake a signal wait",
            workflow_type: "explore.race",
            activity_types: &[],
            declarations: vec![("s".into(), json!({"signals": ["stop"]}))],
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }],
            script: timer_signal,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (40, 1000),
            walks: (3, 200),
        },
        Scenario {
            name: "repair-timer",
            summary: "a blocked run is repaired while its timer fires and a signal arrives",
            workflow_type: "explore.race",
            activity_types: &[],
            declarations: vec![("s".into(), json!({"signals": ["stop"]}))],
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }],
            script: timer_signal,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: false,
            replay_blocks: 2,
            opening: "",
            states: (60, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "repair-cancel",
            summary: "a blocked run with a requested cancellation is repaired while its timer fires",
            workflow_type: "explore.repair",
            activity_types: &["cleanup"],
            declarations: vec![("s".into(), json!({"signals": []}))],
            events: vec![Event::Start, Event::Cancel],
            script: cancelled_timer,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: false,
            replay_blocks: 2,
            opening: "",
            states: (60, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-in-turn",
            summary: "a run is cancelled between the claim and the completion of a turn that ends in a wait",
            workflow_type: "explore.waits",
            activity_types: &["cleanup"],
            declarations: vec![("s".into(), json!({"signals": ["stop"]}))],
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }, Event::Cancel],
            script: cancelled_wait,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: false,
            replay_blocks: 0,
            opening: "",
            states: (60, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-given-up",
            summary: "a worker gives its turn up without a word around a cancellation with little time, and another one still cleans up",
            workflow_type: "explore.waits",
            activity_types: &["cleanup"],
            declarations: vec![("s".into(), json!({"signals": ["stop"]}))],
            events: vec![Event::Start, Event::CancelWithin(30), Event::CancelWithin(60), Event::CancelWithin(600)],
            script: cancelled_wait,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (60, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-lost-worker",
            summary: "a run waits until its cancelled activity has stopped, whose worker is lost, silent or answers late, and still cleans up",
            workflow_type: "explore.lost",
            activity_types: &["long", "cleanup"],
            declarations: vec![("n".into(), Value::Null)],
            events: vec![Event::Start, Event::CancelWithin(30), Event::CancelWithin(600)],
            script: waits_for_stop,
            activity: |kind| match kind {
                "long" => ActivityRules { failures: 0, timeout: true, restart: true, cancellable: true, silent: true, unconfirmed: 0 },
                _ => ActivityRules::default(),
            },
            admits: false,
            lease_expiry: false,
            replay_blocks: 0,
            // The wait has begun; then the worker answers, says nothing or is gone.
            opening: "register[n],start,poll-workflow,turn-step,poll-activity,cancel:30s,poll-workflow,turn-step,heartbeat",
            states: (120, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-scope-exit",
            summary: "a run is cancelled while it waits in a scope, whose exit delivers the run's cancellation, and a cleanup follows",
            workflow_type: "explore.exit",
            activity_types: &["long", "cleanup"],
            declarations: vec![("none".into(), json!({}))],
            events: vec![Event::Start, Event::Cancel],
            script: cancelled_in_scope,
            activity: |kind| match kind {
                "long" => ActivityRules { failures: 0, timeout: false, restart: false, cancellable: true, silent: false, unconfirmed: 0 },
                _ => ActivityRules::default(),
            },
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "register[none],start,poll-workflow,turn-step,turn-step,poll-activity,cancel,poll-workflow,turn-step",
            states: (100, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-named-scope",
            summary: "the Server gives a scope the run's cancellation where the worker said that it waits, and the worker delivers the run's own",
            workflow_type: "explore.named-scope",
            activity_types: &["long", "cleanup"],
            declarations: vec![("none".into(), json!({}))],
            events: vec![Event::Start, Event::Cancel],
            script: named_in_scope,
            activity: |kind| match kind {
                "long" => ActivityRules { failures: 0, timeout: false, restart: false, cancellable: true, silent: false, unconfirmed: 0 },
                _ => ActivityRules::default(),
            },
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (100, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-at-the-end",
            summary: "a run is cancelled at every moment of its last turn, which completes it without another step",
            workflow_type: "explore.end",
            activity_types: &["act"],
            declarations: vec![("s".into(), json!({"signals": []}))],
            events: vec![Event::Start, Event::Cancel],
            script: cancelled_at_the_end,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (60, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "signal-after-cancel",
            summary: "signals and a cancellation meet at a signal wait, in a shield and behind it, and the cleanup waits for the signals that are left",
            workflow_type: "explore.signals",
            activity_types: &[],
            declarations: vec![("n".into(), Value::Null), ("s".into(), json!({"signals": ["stop"]}))],
            events: vec![Event::Start, Event::Signal { name: "stop", value: "one" }, Event::Signal { name: "stop", value: "two" },
                Event::Signal { name: "stop", value: "three" }, Event::Cancel],
            script: signals_after_cancel,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: false,
            replay_blocks: 0,
            opening: "",
            states: (60, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-before-admit",
            summary: "a cancellation comes at any moment around the reservation and the start of an activity, one in a shield and one behind it",
            workflow_type: "explore.reserved",
            activity_types: &["shielded", "plain", "cleanup"],
            declarations: vec![("n".into(), Value::Null)],
            events: vec![Event::Start, Event::Cancel],
            script: reserved_steps,
            activity: |_| ActivityRules::default(),
            admits: true,
            lease_expiry: false,
            replay_blocks: 0,
            opening: "",
            states: (120, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-unconfirmed",
            summary: "in a cleanup of 30 seconds, workers go away before they confirm the only attempt of its activity",
            workflow_type: "explore.unconfirmed",
            activity_types: &["cleanup"],
            declarations: vec![("n".into(), Value::Null)],
            events: vec![Event::Start, Event::CancelWithin(30)],
            script: unconfirmed_steps,
            activity: |_| ActivityRules { unconfirmed: 2, ..ActivityRules::default() },
            admits: true,
            lease_expiry: false,
            replay_blocks: 0,
            opening: "",
            states: (60, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-held",
            summary: "a cancellation comes while activities wait for a worker, one of them in a shield that only the worker knows",
            workflow_type: "explore.held",
            activity_types: &["kept", "plain", "cleanup"],
            declarations: vec![("n".into(), Value::Null)],
            events: vec![Event::Start, Event::Cancel],
            script: held_steps,
            activity: |_| ActivityRules::default(),
            admits: true,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (120, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-named",
            summary: "a worker says where its workflow waits, in a shield it doesn't, and a cancellation, a signal and the end of a step meet there",
            workflow_type: "explore.named",
            activity_types: &["kept", "plain", "cleanup"],
            declarations: vec![("s".into(), json!({"signals": ["stop"]}))],
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }, Event::Cancel],
            script: named_waits,
            activity: |kind| match kind {
                "plain" => ActivityRules { failures: 0, timeout: true, restart: false, cancellable: true, silent: false, unconfirmed: 0 },
                _ => ActivityRules::default(),
            },
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (120, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "time-limit",
            summary: "a signal and a wait's time limit come due in either order, with and without a worker",
            workflow_type: "explore.limit",
            activity_types: &["cleanup"],
            declarations: limit_declaration(),
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }],
            script: time_limit,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: true,
            replay_blocks: 1,
            opening: "",
            states: (50, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "unfit-signal",
            summary: "a wait with a time limit gets a signal that doesn't fit, one that does, and an update beside them",
            workflow_type: "explore.unfit",
            activity_types: &[],
            declarations: limit_declaration(),
            events: vec![Event::Start, Event::Signal { name: "stop", value: "unfit" }, Event::Signal { name: "stop", value: "now" }, Event::Update { name: "bump", value: 2 }],
            script: unfit_signal,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (120, 2000),
            walks: (3, 200),
        },
        Scenario {
            name: "time-limit-update",
            summary: "an update and a wait's time limit come due in either order, with and without a worker",
            workflow_type: "explore.limit",
            activity_types: &["cleanup"],
            declarations: limit_declaration(),
            events: vec![Event::Start, Event::Update { name: "bump", value: 2 }],
            script: time_limit,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: true,
            replay_blocks: 1,
            opening: "",
            states: (50, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "time-limit-cancel",
            summary: "a run is cancelled while a time limit is due and an earlier signal waits for a worker",
            workflow_type: "explore.limit",
            activity_types: &["cleanup"],
            declarations: limit_declaration(),
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }, Event::Cancel],
            script: time_limit,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: false,
            replay_blocks: 1,
            opening: "",
            states: (60, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "scope-policy",
            summary: "a run is cancelled around a cancel_remaining group in a scope whose failing member cancels the other",
            workflow_type: "explore.policy",
            activity_types: &["act", "cleanup"],
            declarations: vec![("none".into(), json!({}))],
            events: vec![Event::Start, Event::Cancel],
            script: scope_policy,
            activity: |kind| match kind {
                "act" => ActivityRules { failures: 1, timeout: false, restart: false, cancellable: false, silent: false, unconfirmed: 0 },
                _ => ActivityRules::default(),
            },
            admits: false,
            lease_expiry: false,
            replay_blocks: 0,
            opening: "",
            states: (60, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-settle",
            summary: "a run is cancelled around a settle group of an activity that may fail and a condition that stays false, and the cleanup runs",
            workflow_type: "explore.settle",
            activity_types: &["act", "cleanup"],
            declarations: vec![("none".into(), json!({}))],
            events: vec![Event::Start, Event::Cancel],
            script: cancelled_settle,
            activity: |kind| match kind {
                "act" => ActivityRules { failures: 1, timeout: false, restart: false, cancellable: false, silent: false, unconfirmed: 0 },
                _ => ActivityRules::default(),
            },
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "start,register[none],poll-workflow,turn-step,poll-activity",
            states: (50, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-before-scope",
            summary: "a run is cancelled around a turn that checkpoints a side effect, opens a scope and waits in it",
            workflow_type: "explore.prefix",
            activity_types: &["cleanup"],
            declarations: vec![("s".into(), json!({"signals": ["stop"]}))],
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }, Event::Cancel],
            script: cancelled_scope_prefix,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: false,
            replay_blocks: 0,
            opening: "",
            states: (60, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "cancel-child-update",
            summary: "a run is cancelled while it waits for a child or an activity to stop, and an update arrives",
            workflow_type: "explore.child",
            activity_types: &["long", "cleanup"],
            declarations: vec![(
                "u".into(),
                json!({"signals": [], "updates": ["bump"], "update_validators": [],
                    "update_contracts": [{"name": "bump", "parameters": [{"name": "n", "type": "int"}]}]}),
            )],
            events: vec![Event::Start, Event::Cancel, Event::Update { name: "bump", value: 2 }],
            script: cancelled_child,
            activity: |kind| ActivityRules { failures: 0, timeout: false, restart: false, cancellable: kind == "long", silent: false, unconfirmed: 0 },
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "start,register[u],poll-workflow,turn-step,cancel,poll-workflow,turn-step",
            states: (60, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "conditions-together",
            summary: "a signal and an update end the conditions of a group, whose timer fires meanwhile",
            workflow_type: "explore.conditions",
            activity_types: &["cleanup"],
            declarations: limit_declaration(),
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }, Event::Update { name: "bump", value: 2 }],
            script: conditions_together,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (48, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "update-takes-message",
            summary: "an update takes a message of a stream while a signal arrives and the main program waits for a condition",
            workflow_type: "explore.update-message",
            activity_types: &[],
            declarations: limit_declaration(),
            events: vec![Event::Start, Event::Message { value: "one" }, Event::Update { name: "bump", value: 2 }, Event::Signal { name: "stop", value: "now" }],
            script: update_takes_message,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (60, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "condition-race",
            summary: "a signal, an update and a timer race for one condition",
            workflow_type: "explore.condition-race",
            activity_types: &["cleanup"],
            declarations: limit_declaration(),
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }, Event::Update { name: "bump", value: 2 }],
            script: condition_race,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (48, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "older-condition",
            summary: "a signal, an update, a time limit and a cancellation meet at a condition older than another open one",
            workflow_type: "explore.older-condition",
            activity_types: &["cleanup"],
            declarations: limit_declaration(),
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }, Event::Update { name: "bump", value: 2 }, Event::Cancel],
            script: older_condition,
            activity: |_| ActivityRules::default(),
            admits: false,
            lease_expiry: false,
            replay_blocks: 0,
            opening: "",
            states: (48, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "scope-behind-wait",
            summary: "a checkpoint opens a wait with a time limit, and a scope with an activity opens behind it",
            workflow_type: "explore.scope-behind-wait",
            activity_types: &["act"],
            declarations: vec![("s".into(), json!({"signals": ["stop"]}))],
            events: vec![Event::Start, Event::Signal { name: "stop", value: "now" }],
            script: scope_behind_wait,
            activity: |_| ActivityRules { failures: 0, timeout: true, restart: false, cancellable: false, silent: false, unconfirmed: 0 },
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (48, 1500),
            walks: (3, 200),
        },
        Scenario {
            name: "mixed",
            summary: "two signals, an update, a query, an activity with retry and a timer at once",
            workflow_type: "explore.mixed",
            activity_types: &["act"],
            declarations: vec![(
                "s+q+u".into(),
                json!({"signals": ["note", "stop"], "queries": ["state"], "query_contracts": [{"name": "state", "parameters": []}],
                    "updates": ["bump"], "update_validators": [],
                    "update_contracts": [{"name": "bump", "parameters": [{"name": "n", "type": "int"}]}]}),
            )],
            events: vec![
                Event::Start,
                Event::Signal { name: "note", value: "first" },
                Event::Update { name: "bump", value: 3 },
                Event::Query { name: "state" },
                Event::Signal { name: "stop", value: "now" },
            ],
            script: mixed,
            activity: |_| ActivityRules { failures: 1, timeout: true, restart: false, cancellable: false, silent: false, unconfirmed: 0 },
            admits: false,
            lease_expiry: true,
            replay_blocks: 0,
            opening: "",
            states: (0, 3000),
            walks: (8, 600),
        },
    ]
});

/// Every shape of a command contract that declares these signals: queries
/// absent, as names, or as names with contracts; updates absent, as names
/// (no validators), or as names with contracts.
fn declaration_shapes(signals: &[&str]) -> Vec<(String, Value)> {
    let queries = [
        ("", json!({})),
        ("+q", json!({"queries": ["state"]})),
        ("+qc", json!({"queries": ["state"], "query_contracts": [{"name": "state", "parameters": []}]})),
    ];
    let updates = [
        ("", json!({})),
        ("+u", json!({"updates": ["bump"], "update_validators": []})),
        (
            "+uc",
            json!({"updates": ["bump"], "update_validators": [],
                "update_contracts": [{"name": "bump", "parameters": [{"name": "n", "type": "int"}]}]}),
        ),
    ];
    let mut shapes = Vec::new();
    for (query_label, query) in &queries {
        for (update_label, update) in &updates {
            let mut contract = json!({"signals": signals});
            for part in [query, update] {
                for (key, value) in part.as_object().unwrap() {
                    contract[key] = value.clone();
                }
            }
            shapes.push((format!("s{query_label}{update_label}"), contract));
        }
    }
    shapes
}

fn complete_workflow(value: &str) -> Value {
    json!({"type": "complete_workflow", "result": envelope(Payload::String(value.into()))})
}

fn schedule(activity_type: &str, extra: Value) -> Value {
    let mut command = json!({"type": "schedule_activity", "activity_type": activity_type,
        "arguments": envelope(Payload::Array(vec![]))});
    for (key, value) in extra.as_object().unwrap() {
        command[key] = value.clone();
    }
    command
}

/// The terminal outcome event of the activity at `sequence`, if any.
fn outcome<'a>(turn: &'a Turn, activity_type: &str) -> Option<&'a Value> {
    turn.history.iter().find(|event| {
        matches!(event["event_type"].as_str(), Some("ActivityCompleted" | "ActivityFailed" | "ActivityTimedOut" | "ActivityCancelled"))
            && event["payload"]["activity_type"] == activity_type
    })
}

/// A handler-only signal: the run waits on a long timer and completes when
/// the signal reaches it.
fn signal_handler(turn: &Turn) -> Step {
    if let Some(value) = turn.delivered("stop").first() {
        return Step::Complete(vec![complete_workflow(&format!("stopped:{value}"))]);
    }
    if !turn.has("TimerScheduled") {
        return Step::Complete(vec![json!({"type": "start_timer", "delay_seconds": 3600})]);
    }
    Step::Complete(vec![])
}

/// An activity (two attempts, 90 seconds start-to-close) and a handler-only
/// signal; completes once both have happened. A task's lease lasts 60 seconds,
/// so the activity times out clearly after a first lease has ended and clearly
/// before a renewed one does.
fn activity_signal(turn: &Turn) -> Step {
    if !turn.has("ActivityScheduled") {
        return Step::Complete(vec![schedule(
            "act",
            json!({"start_to_close_timeout": 90, "retry_policy": {"max_attempts": 2, "backoff_seconds": [300]}}),
        )]);
    }
    let signalled = turn.delivered("stop");
    match (outcome(turn, "act"), signalled.first()) {
        (Some(done), Some(value)) => {
            Step::Complete(vec![complete_workflow(&format!("{}:{value}", done["event_type"].as_str().unwrap_or("?")))])
        }
        _ => Step::Complete(vec![]),
    }
}

/// An update applied while an activity runs; completes when the activity has an
/// outcome. The model's worker answers the updates itself.
fn update(turn: &Turn) -> Step {
    if !turn.has("ActivityScheduled") {
        return Step::Complete(vec![schedule(
            "act",
            json!({"start_to_close_timeout": 90, "retry_policy": {"max_attempts": 2, "backoff_seconds": [300]}}),
        )]);
    }
    Step::Complete(if outcome(turn, "act").is_some() { vec![complete_workflow("updated")] } else { vec![] })
}

/// A scenario with a planted bug, to prove the search itself. It isn't one of
/// [`SCENARIOS`]. The worker sends an unknown command when both timers fired
/// before `go` arrived and no turn ran between the two. Only an ordering with
/// two clock steps in a row and more steps after them gets there: a drain
/// sends `go` before it moves the clock.
pub(crate) static PLANTED: LazyLock<Scenario> = LazyLock::new(|| Scenario {
    name: "planted",
    summary: "a planted bug that needs two early clock steps",
    workflow_type: "explore.planted",
    activity_types: &[],
    declarations: vec![("s".into(), json!({"signals": ["go"]}))],
    events: vec![Event::Start, Event::Signal { name: "go", value: "now" }],
    script: planted,
    activity: |_| ActivityRules::default(),
    admits: false,
    lease_expiry: false,
    replay_blocks: 0,
    opening: "",
    states: (0, 0),
    walks: (0, 0),
});

fn planted(turn: &Turn) -> Step {
    if !turn.has("TimerScheduled") {
        return Step::Complete(vec![
            json!({"type": "start_timer", "delay_seconds": 600}),
            json!({"type": "start_timer", "delay_seconds": 900}),
        ]);
    }
    let kinds: Vec<&str> = turn.history.iter().filter_map(|event| event["event_type"].as_str()).collect();
    if kinds.windows(3).any(|three| three == ["TimerFired", "TimerFired", "SignalReceived"]) {
        return Step::Complete(vec![json!({"type": "planted_bug"})]);
    }
    if turn.of("TimerFired").count() == 2 && !turn.delivered("go").is_empty() {
        return Step::Complete(vec![complete_workflow("both fired")]);
    }
    // A turn between the two timers leaves its mark in history.
    if turn.has("TimerFired") && !turn.has("SideEffectRecorded") {
        return Step::Complete(vec![json!({"type": "record_side_effect", "result": envelope(Payload::Null)})]);
    }
    Step::Complete(vec![])
}

/// Awaits two timers together inside a scope, as an SDK's all-of does.
fn group_update(turn: &Turn) -> Step {
    if !turn.has("TimerScheduled") {
        let opened = turn.of("CancellationScopeOpened").next().and_then(|event| event["payload"]["scope_id"].as_str().map(str::to_owned));
        let scope = opened.or_else(|| turn.calls.iter().find_map(|call| call["scope_id"].as_str().map(str::to_owned)));
        let Some(scope) = scope else {
            return Step::Call(
                "cancellation-scopes/open",
                json!({"sequence": turn.next_sequence(), "parent_scope_id": "root", "shield_parent": false}),
            );
        };
        let members = [
            json!({"type": "start_timer", "delay_seconds": 600}),
            json!({"type": "start_timer", "delay_seconds": 900}),
        ];
        let members = members.into_iter().enumerate().map(|(index, mut command)| {
            // The scope is step 1, so the group starts at step 2.
            let frame = json!({"parallel_group_id": "parallel-timers:2:2", "parallel_group_kind": "timer",
                "parallel_group_base_sequence": 2, "parallel_group_size": 2, "parallel_group_index": index});
            for (field, value) in frame.as_object().unwrap() {
                command[field] = value.clone();
            }
            command["parallel_group_path"] = json!([frame]);
            command["cancellation_scope_id"] = json!(scope);
            command
        });
        return Step::Complete(members.collect());
    }
    if turn.of("TimerFired").count() == 2 {
        return Step::Complete(vec![complete_workflow("both fired")]);
    }
    Step::Complete(vec![])
}

/// Opens a scope around a `wait_cancellation_completed` activity and waits
/// for `stop`; the signal requests the scope's cancellation, the turn
/// prepares and delivers it at the activity, and once it is delivered a
/// cleanup activity runs and the run completes.
fn scope_cancel(turn: &Turn) -> Step {
    let long = schedule("long", json!({"cancellation_policy": "wait_cancellation_completed", "heartbeat_timeout": 300, "start_to_close_timeout": 900}));
    stopped_member(turn, "activity", long)
}

/// The same with a child, and the run is cancelled instead. The child may need
/// its whole cleanup time, and the scope waits for a third of it. So nothing
/// but the end of that wait may wake the run (Server #2432).
fn scope_cancel_child(turn: &Turn) -> Step {
    stopped_member(turn, "child", json!({"type": "start_child_workflow", "workflow_type": model::CHILD_TYPE, "queue": model::CHILD_QUEUE,
        "arguments": envelope(Payload::Array(vec![])), "cancellation_policy": "wait_cancellation_completed"}))
}

fn stopped_member(turn: &Turn, kind: &str, mut member: Value) -> Step {
    let opened = turn.of("CancellationScopeOpened").next().and_then(|event| event["payload"]["scope_id"].as_str().map(str::to_owned));
    let scope = opened.or_else(|| turn.calls.iter().find_map(|call| call["scope_id"].as_str().map(str::to_owned)));
    let Some(scope) = scope else {
        return Step::Call(
            "cancellation-scopes/open",
            json!({"sequence": turn.next_sequence(), "parent_scope_id": "root", "shield_parent": false}),
        );
    };
    let long = turn.history.iter().find(|event| event["event_type"] == "ChildWorkflowScheduled" || event["payload"]["activity_type"] == "long");
    let Some(long) = long else {
        member["cancellation_scope_id"] = json!(scope);
        let signal = (kind == "activity").then(|| json!({"type": "open_signal_wait", "signal_name": "stop"}));
        return Step::Complete([Some(member), signal].into_iter().flatten().collect());
    };
    let long_sequence = long["payload"]["sequence"].clone();
    if outcome(turn, "cleanup").is_some() {
        return Step::Complete(vec![complete_workflow("scope cancelled")]);
    }
    let cleanup = turn.of("ActivityScheduled").any(|event| event["payload"]["activity_type"] == "cleanup");
    if cleanup {
        return Step::Complete(vec![]);
    }
    let over = turn.history.iter().any(|event| model::CHILD_ENDED.contains(&event["event_type"].as_str().unwrap_or_default()));
    if kind == "activity" && turn.delivered("stop").is_empty() {
        return Step::Complete(vec![]);
    }
    let request = turn
        .history
        .iter()
        .find(|event| matches!(event["event_type"].as_str(), Some("ScopeCancellationRequested" | "CancellationScopeRequested")))
        .and_then(|event| event["payload"]["request_id"].as_str().map(str::to_owned));
    let Some(request) = request else {
        if kind == "child" {
            return Step::Complete(if over { vec![complete_workflow("the child was faster")] } else { vec![] });
        }
        return Step::Complete(vec![json!({"type": "request_scope_cancellation", "scope_id": scope, "reason": "stop signal"})]);
    };
    let delivered = turn.has("CancellationScopeDelivered") || turn.calls.iter().any(|call| call["delivered"] == true);
    // The step finished before the request reached it: there is
    // nothing to deliver at, and the scope's work is done.
    let finished = outcome(turn, "long").is_some()
        || over
        || turn.calls.iter().any(|call| call["reason"] == "cancellation_delivery_not_eligible");
    if delivered || finished {
        return Step::Complete(vec![schedule("cleanup", json!({"start_to_close_timeout": 300}))]);
    }
    let at = json!({"scope_id": scope, "request_id": request, "sequence": long_sequence, "call_kind": kind,
        "accepts_cleanup_ends_at": true});
    match turn.calls.len() {
        0 => Step::Call("cancellation-scopes/prepare", at),
        1 => Step::Call("cancellation-scopes/deliver", at),
        // Not delivered yet: the stop acknowledgement wakes the run again.
        _ => Step::Complete(vec![]),
    }
}

/// One activity, then the run's completion.
fn cleanup_then_complete(turn: &Turn) -> Step {
    Step::Complete(if outcome(turn, "cleanup").is_some() {
        vec![complete_workflow("cleaned up")]
    } else if turn.of("ActivityScheduled").any(|event| event["payload"]["activity_type"] == "cleanup") {
        vec![]
    } else {
        vec![schedule("cleanup", json!({"start_to_close_timeout": 300}))]
    })
}

/// A `cancel_remaining` group of an activity and a timer inside a scope, then
/// a timer in the same scope. A failed activity makes the Server cancel the
/// group's timer, and the run's cancellation has to pass through the scope
/// afterwards as well (Server #2077). One cleanup activity follows it.
fn scope_policy(turn: &Turn) -> Step {
    let opened = turn.of("CancellationScopeOpened").next().and_then(|event| event["payload"]["scope_id"].as_str().map(str::to_owned));
    let scope = opened.or_else(|| turn.calls.iter().find_map(|call| call["opened"].as_bool().and(call["scope_id"].as_str()).map(str::to_owned)));
    // A run cancelled before it opened the scope is told at its first step.
    let told = turn.has("CooperativeCancellationDelivered") || scope.is_none() && turn.calls.iter().any(|call| call["delivered"] == true);
    let request = turn.task["cancellation_request"]["request_id"].as_str();
    if let Some(request) = request.filter(|_| scope.is_none() && !told) {
        return Step::Call("deliver-cancellation", json!({"request_id": request, "sequence": 1, "call_kind": "activity"}));
    }
    if told {
        return cleanup_then_complete(turn);
    }
    let Some(scope) = scope else {
        return Step::Call("cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root", "shield_parent": false}));
    };
    let delivered = turn.has("CancellationScopeDelivered") || turn.calls.iter().any(|call| call["delivered"] == true);
    if delivered {
        return cleanup_then_complete(turn);
    }
    let fired = |sequence: i64| turn.of("TimerFired").any(|event| event["payload"]["sequence"] == sequence);
    let failed = turn.has("ActivityFailed") || turn.has("ActivityTimedOut");
    let resolved = failed || turn.has("ActivityCompleted") && fired(3);
    if fired(4) {
        return Step::Complete(vec![complete_workflow("slept")]);
    }
    let request = turn.of("CancellationScopeRequested").next().and_then(|event| event["payload"]["request_id"].as_str());
    if let Some(request) = request {
        // A preparation fixes the boundary: a worker that lost its task after
        // it finishes the same delivery, even if the group has ended since.
        let prepared = turn.of("CancellationScopeDeliveryPrepared").any(|event| event["payload"]["sequence"] == 2);
        let at = if resolved && !prepared {
            json!({"scope_id": scope, "request_id": request, "sequence": 4, "call_kind": "timer"})
        } else if turn.has("ActivityScheduled") {
            json!({"scope_id": scope, "request_id": request, "sequence": 2, "call_kind": "parallel", "sequence_span": 2})
        } else {
            json!({"scope_id": scope, "request_id": request, "sequence": 2, "call_kind": "activity"})
        };
        return if turn.calls.iter().any(|call| call["prepared"] == true) {
            Step::Call("cancellation-scopes/deliver", at)
        } else {
            Step::Call("cancellation-scopes/prepare", at)
        };
    }
    if !turn.has("ActivityScheduled") {
        let members = [
            schedule("act", json!({"retry_policy": {"max_attempts": 1}, "start_to_close_timeout": 300})),
            json!({"type": "start_timer", "delay_seconds": 600}),
        ];
        return Step::Complete(members.into_iter().enumerate().map(|(index, mut command)| {
            let frame = json!({"parallel_group_id": "parallel-calls:2:2", "parallel_group_kind": "mixed", "parallel_group_base_sequence": 2,
                "parallel_group_size": 2, "parallel_group_index": index, "parallel_group_policy": "cancel_remaining"});
            command.as_object_mut().unwrap().extend(frame.as_object().unwrap().clone());
            command["parallel_group_path"] = json!([frame]);
            command["cancellation_scope_id"] = json!(scope);
            command
        }).collect());
    }
    if resolved && !turn.of("TimerScheduled").any(|event| event["payload"]["sequence"] == 4) {
        return Step::Complete(vec![json!({"type": "start_timer", "delay_seconds": 900, "cancellation_scope_id": scope})]);
    }
    Step::Complete(vec![])
}

/// An activity in a scope that has to stop first. The scope gets the run's
/// cancellation, its exit the run's own one, and one cleanup activity follows
/// (durable-workflow/.github#904).
fn cancelled_in_scope(turn: &Turn) -> Step {
    let at = |kind: &str, sequence: i64| turn.task["cancellation_request"]["request_id"].as_str()
        .map(|request| Step::Call("deliver-cancellation", json!({"request_id": request, "sequence": sequence, "call_kind": kind})));
    let told = turn.has("CooperativeCancellationDelivered")
        || turn.calls.iter().any(|call| call["delivered"] == true && matches!(call["call_kind"].as_str(), Some("activity" | "cancellation_scope")) && call["scope_id"].is_null());
    if told {
        return cleanup_then_complete(turn);
    }
    let opened = turn.of("CancellationScopeOpened").next().and_then(|event| event["payload"]["scope_id"].as_str().map(str::to_owned));
    let scope = opened.or_else(|| turn.calls.iter().find_map(|call| call["opened"].as_bool().and(call["scope_id"].as_str()).map(str::to_owned)));
    let Some(scope) = scope else {
        // A run cancelled before it opened the scope is told at its first step.
        return at("activity", 1)
            .unwrap_or_else(|| Step::Call("cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root", "shield_parent": false})));
    };
    if turn.has("CancellationScopeDelivered") || turn.calls.iter().any(|call| call["delivered"] == true) {
        return at("cancellation_scope", 3).unwrap_or(Step::Complete(vec![]));
    }
    // An activity that ended before the request stays done, and so is the workflow.
    let prepared = turn.has("CancellationScopeDeliveryPrepared");
    if !prepared && outcome(turn, "long").is_some_and(|event| event["event_type"] != "ActivityCancelled") {
        return Step::Complete(vec![complete_workflow("done")]);
    }
    if let Some(request) = turn.of("CancellationScopeRequested").next().and_then(|event| event["payload"]["request_id"].as_str()) {
        let inside = json!({"scope_id": scope, "request_id": request, "sequence": 2, "call_kind": "activity"});
        return if turn.calls.iter().any(|call| call["prepared"] == true && call["delivered"] == false && call["reason"].is_string()) {
            // Held: the end of the activity wakes the run.
            Step::Complete(vec![])
        } else if turn.calls.iter().any(|call| call["prepared"] == true) {
            Step::Call("cancellation-scopes/deliver", inside)
        } else {
            Step::Call("cancellation-scopes/prepare", inside)
        };
    }
    Step::Complete(if turn.has("ActivityScheduled") {
        vec![]
    } else {
        vec![schedule("long", json!({"cancellation_scope_id": scope, "cancellation_policy": "wait_cancellation_completed", "start_to_close_timeout": 300}))]
    })
}

/// The same, and the worker says that the workflow waits for the activity.
fn named_in_scope(turn: &Turn) -> Step {
    let scope = turn.of("CancellationScopeOpened").next().map(|event| event["payload"]["scope_id"].clone())
        .or_else(|| turn.calls.iter().find(|call| call["opened"] == true).map(|call| call["scope_id"].clone()));
    match (cancelled_in_scope(turn), scope) {
        (Step::Complete(commands), Some(scope)) if !turn.has("CancellationScopeRequested") && !commands.iter().any(|command| command["type"] == "complete_workflow") =>
            Step::CompleteAt(commands, json!({"scope_id": scope, "sequence": 2, "call_kind": "activity"})),
        (step, _) => step,
    }
}

/// A `settle` group of an activity and a condition that never comes true. The
/// workflow waits for both, whatever becomes of the activity, so a cancellation
/// always reaches it there (Server #2252). One cleanup activity follows it.
fn cancelled_settle(turn: &Turn) -> Step {
    if turn.has("CooperativeCancellationDelivered") || turn.calls.iter().any(|call| call["delivered"] == true) {
        return cleanup_then_complete(turn);
    }
    if let Some(request) = turn.task["cancellation_request"]["request_id"].as_str().filter(|_| turn.calls.is_empty()) {
        return Step::Call("deliver-cancellation", json!({"request_id": request, "sequence": 1, "call_kind": "parallel", "sequence_span": 2}));
    }
    if turn.has("ActivityScheduled") {
        return Step::Complete(vec![]);
    }
    let members = [
        schedule("act", json!({"retry_policy": {"max_attempts": 1}, "start_to_close_timeout": 300})),
        json!({"type": "open_condition_wait", "condition_key": "never",
            "condition_definition_fingerprint": format!("sha256:{}", "a".repeat(64))}),
    ];
    Step::Complete(members.into_iter().enumerate().map(|(index, mut command)| {
        let frame = json!({"parallel_group_id": "parallel-calls:1:2", "parallel_group_kind": "mixed", "parallel_group_base_sequence": 1,
            "parallel_group_size": 2, "parallel_group_index": index, "parallel_group_policy": "settle"});
        command.as_object_mut().unwrap().extend(frame.as_object().unwrap().clone());
        command["parallel_group_path"] = json!([frame]);
        command
    }).collect())
}

/// An activity and a long timer; completes when both have resolved.
fn closing(turn: &Turn) -> Step {
    if !turn.has("ActivityScheduled") {
        return Step::Complete(vec![
            schedule("act", json!({"start_to_close_timeout": 90})),
            json!({"type": "start_timer", "delay_seconds": 600}),
        ]);
    }
    if outcome(turn, "act").is_some() && turn.has("TimerFired") {
        return Step::Complete(vec![complete_workflow("both resolved")]);
    }
    Step::Complete(vec![])
}

/// A signal wait raced by a timer; whichever resolves first completes the run.
fn timer_signal(turn: &Turn) -> Step {
    if !turn.has("TimerScheduled") {
        return Step::Complete(vec![
            json!({"type": "start_timer", "delay_seconds": 600}),
            json!({"type": "open_signal_wait", "signal_name": "stop"}),
        ]);
    }
    if let Some(value) = turn.delivered("stop").first() {
        return Step::Complete(vec![complete_workflow(&format!("signal:{value}"))]);
    }
    if turn.has("TimerFired") {
        return Step::Complete(vec![complete_workflow("timer")]);
    }
    Step::Complete(vec![])
}

/// A timer, then a completed run. When the run's cancellation is requested, it
/// is delivered at the timer, or at the wait after it, and one cleanup
/// activity follows.
fn cancelled_timer(turn: &Turn) -> Step {
    let request = &turn.task["cancellation_request"];
    let delivered = turn.has("CooperativeCancellationDelivered") || turn.calls.iter().any(|call| call["delivered"] == true);
    if delivered {
        return Step::Complete(if outcome(turn, "cleanup").is_some() {
            vec![complete_workflow("cleaned up")]
        } else if turn.has("ActivityScheduled") {
            vec![]
        } else {
            vec![schedule("cleanup", json!({"start_to_close_timeout": 300}))]
        });
    }
    if let Some(request_id) = request["request_id"].as_str().filter(|_| turn.calls.is_empty()) {
        let sequence = if turn.has("TimerFired") { 2 } else { 1 };
        return Step::Call("deliver-cancellation", json!({"request_id": request_id, "sequence": sequence, "call_kind": "timer"}));
    }
    Step::Complete(if turn.has("TimerFired") {
        vec![complete_workflow("timer")]
    } else if turn.has("TimerScheduled") {
        vec![]
    } else {
        vec![json!({"type": "start_timer", "delay_seconds": 600})]
    })
}

/// A turn that ends in a signal wait, then one that ends in a condition wait.
/// Neither step may follow a cancellation request, so a request that arrives
/// during such a turn has to bring the task back with it (Server #2078). The
/// request is delivered at the open wait and one cleanup activity follows.
fn cancelled_wait(turn: &Turn) -> Step {
    let request = &turn.task["cancellation_request"];
    let delivered = turn.has("CooperativeCancellationDelivered") || turn.calls.iter().any(|call| call["delivered"] == true);
    if delivered {
        return cleanup_then_complete(turn);
    }
    // A timer that has fired resolves the wait before any request can.
    let timed_out = turn.has("TimerFired");
    let signalled = !turn.delivered("stop").is_empty();
    if let Some(request_id) = request["request_id"].as_str().filter(|_| turn.calls.is_empty() && !timed_out) {
        // A signal that came before the first task has no wait, and its handler takes it.
        let (sequence, kind) = if signalled { (1 + turn.of("SignalWaitOpened").count(), "condition") } else { (1, "signal") };
        return Step::Call("deliver-cancellation", json!({"request_id": request_id, "sequence": sequence, "call_kind": kind}));
    }
    Step::Complete(if timed_out {
        vec![complete_workflow("timed out")]
    } else if signalled && !turn.has("ConditionWaitOpened") {
        vec![json!({"type": "open_condition_wait", "condition_key": "never", "timeout_seconds": 600,
            "condition_definition_fingerprint": format!("sha256:{}", "a".repeat(64))})]
    } else if !signalled && !turn.has("SignalWaitOpened") {
        vec![json!({"type": "open_signal_wait", "signal_name": "stop"})]
    } else {
        vec![]
    })
}

/// One activity that has to stop before the workflow gets its cancellation,
/// then the cleanup.
fn waits_for_stop(turn: &Turn) -> Step {
    if turn.has("CooperativeCancellationDelivered") || turn.calls.iter().any(|call| call["delivered"] == true) {
        return cleanup_then_complete(turn);
    }
    if outcome(turn, "long").is_some_and(|event| event["event_type"] != "ActivityCancelled") {
        return Step::Complete(vec![complete_workflow("done")]);
    }
    if let Some(request) = turn.task["cancellation_request"]["request_id"].as_str().filter(|_| turn.calls.is_empty()) {
        return Step::Call("deliver-cancellation", json!({"request_id": request, "sequence": 1, "call_kind": "activity"}));
    }
    Step::Complete(if turn.has("ActivityScheduled") {
        vec![]
    } else {
        vec![schedule("long", json!({"cancellation_policy": "wait_cancellation_completed", "start_to_close_timeout": 20, "retry_policy": {"max_attempts": 1}}))]
    })
}

/// One activity, then the end. The run's cancellation is delivered at the
/// activity while that is open. Afterwards no step is left that could take it.
fn cancelled_at_the_end(turn: &Turn) -> Step {
    let delivered = turn.has("CooperativeCancellationDelivered") || turn.calls.iter().any(|call| call["delivered"] == true);
    let resolved = outcome(turn, "act").is_some();
    if delivered || resolved {
        return Step::Complete(vec![complete_workflow(if delivered { "stopped" } else { "shipped" })]);
    }
    if let Some(request) = turn.task["cancellation_request"]["request_id"].as_str().filter(|_| turn.calls.is_empty()) {
        return Step::Call("deliver-cancellation", json!({"request_id": request, "sequence": 1, "call_kind": "activity"}));
    }
    Step::Complete(if turn.has("ActivityScheduled") { vec![] } else { vec![schedule("act", json!({"start_to_close_timeout": 300}))] })
}

/// Takes three signals, one after the other, the first one in a shield. A
/// cancellation ends the wait it is delivered at, and the cleanup waits for the
/// signals that are left. A signal that history gives to the ended wait is lost
/// to the workflow, so the run then stands still. So does one whose shielded
/// wait never gets its signal.
fn signals_after_cancel(turn: &Turn) -> Step {
    let ended = turn.of("CooperativeCancellationDelivered").next().map(|event| event["payload"]["sequence"].clone());
    let waits: Vec<_> = turn.of("SignalWaitOpened").map(|event| &event["payload"]).filter(|wait| ended.as_ref() != Some(&wait["sequence"])).collect();
    let applied: Vec<_> = turn.of("SignalApplied").map(|event| &event["payload"]["signal_wait_id"]).collect();
    let taken = applied.iter().filter(|id| id.is_null() || waits.iter().any(|wait| wait["signal_wait_id"] == ***id)).count();
    if taken == 3 {
        return Step::Complete(vec![complete_workflow("all")]);
    }
    let open = waits.iter().find(|wait| !applied.contains(&&wait["signal_wait_id"]));
    let delivered = turn.calls.iter().any(|call| call["delivered"] == true);
    if let Some(request_id) = turn.task["cancellation_request"]["request_id"].as_str().filter(|_| taken > 0 && ended.is_none() && turn.calls.is_empty()) {
        let sequence = open.map_or_else(|| json!(turn.next_sequence()), |wait| wait["sequence"].clone());
        return Step::Call("deliver-cancellation", json!({"request_id": request_id, "sequence": sequence, "call_kind": "signal"}));
    }
    Step::Complete(if open.is_some() && !delivered { vec![] } else { vec![json!({"type": "open_signal_wait", "signal_name": "stop"})] })
}

/// An activity in a shield, then one behind it, at which a cancellation is
/// delivered. One cleanup activity follows.
fn reserved_steps(turn: &Turn) -> Step {
    if turn.has("CooperativeCancellationDelivered") || turn.calls.iter().any(|call| call["delivered"] == true) {
        return cleanup_then_complete(turn);
    }
    let opened = turn.of("CancellationScopeOpened").next().map(|event| event["payload"]["scope_id"].clone());
    let Some(scope) = opened.or_else(|| turn.calls.iter().find(|call| call["opened"] == true).map(|call| call["scope_id"].clone())) else {
        return Step::Call("cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root", "shield_parent": true}));
    };
    let scheduled = |name: &str| turn.of("ActivityScheduled").any(|event| event["payload"]["activity_type"] == name);
    if outcome(turn, "shielded").is_none() {
        return Step::Complete(if scheduled("shielded") { vec![] } else { vec![schedule("shielded", json!({"cancellation_scope_id": scope}))] });
    }
    if outcome(turn, "plain").is_some() {
        return Step::Complete(vec![complete_workflow("all")]);
    }
    if let Some(request_id) = turn.task["cancellation_request"]["request_id"].as_str() {
        return Step::Call("deliver-cancellation", json!({"request_id": request_id, "sequence": 3, "call_kind": "activity"}));
    }
    Step::Complete(if scheduled("plain") { vec![] } else { vec![schedule("plain", json!({}))] })
}

/// A wait for a signal that never comes, at which a cancellation is delivered,
/// and one cleanup activity.
fn unconfirmed_steps(turn: &Turn) -> Step {
    if turn.has("CooperativeCancellationDelivered") || turn.calls.iter().any(|call| call["delivered"] == true) {
        return cleanup_then_complete(turn);
    }
    if let Some(request_id) = turn.task["cancellation_request"]["request_id"].as_str() {
        return Step::Call("deliver-cancellation", json!({"request_id": request_id, "sequence": 1, "call_kind": "signal"}));
    }
    Step::Complete(if turn.has("SignalWaitOpened") { vec![] } else { vec![json!({"type": "open_signal_wait", "signal_name": "never"})] })
}

/// An activity in a shield of the worker's own, so that the Server can't know
/// that the cancellation leaves it open, and then one without a shield. The
/// workflow takes the cancellation only after the first.
fn held_steps(turn: &Turn) -> Step {
    if turn.has("CooperativeCancellationDelivered") || turn.calls.iter().any(|call| call["delivered"] == true) {
        return cleanup_then_complete(turn);
    }
    let scheduled = |name: &str| turn.of("ActivityScheduled").any(|event| event["payload"]["activity_type"] == name);
    if outcome(turn, "kept").is_none() {
        return Step::Complete(if scheduled("kept") { vec![] } else { vec![schedule("kept", json!({}))] });
    }
    if outcome(turn, "plain").is_some() {
        return Step::Complete(vec![complete_workflow("all")]);
    }
    if let Some(request_id) = turn.task["cancellation_request"]["request_id"].as_str() {
        return Step::Call("deliver-cancellation", json!({"request_id": request_id, "sequence": 2, "call_kind": "activity"}));
    }
    Step::Complete(if scheduled("plain") { vec![] } else { vec![schedule("plain", json!({}))] })
}

/// An activity in a shield, one outside that has to stop first, and a signal
/// wait. The worker names the last two as the places where it waits, so a
/// cancellation is there before its next task, if nothing else has come.
fn named_waits(turn: &Turn) -> Step {
    if turn.has("CooperativeCancellationDelivered") || turn.calls.iter().any(|call| call["delivered"] == true) {
        return cleanup_then_complete(turn);
    }
    let scheduled = |name: &str| turn.of("ActivityScheduled").any(|event| event["payload"]["activity_type"] == name);
    if outcome(turn, "kept").is_none() {
        return Step::Complete(if scheduled("kept") { vec![] } else { vec![schedule("kept", json!({}))] });
    }
    let running = outcome(turn, "plain").is_none_or(|event| event["event_type"] == "ActivityCancelled");
    if !running && !turn.delivered("stop").is_empty() {
        return Step::Complete(vec![complete_workflow("all")]);
    }
    let point = if running { json!({"sequence": 2, "call_kind": "activity"}) } else { json!({"sequence": 3, "call_kind": "signal"}) };
    if let Some(request_id) = turn.task["cancellation_request"]["request_id"].as_str().filter(|_| turn.calls.is_empty()) {
        let mut body = point;
        body["request_id"] = json!(request_id);
        return Step::Call("deliver-cancellation", body);
    }
    let commands = if running && !scheduled("plain") {
        vec![schedule("plain", json!({"cancellation_policy": "wait_cancellation_completed", "start_to_close_timeout": 300, "retry_policy": {"max_attempts": 1}}))]
    } else if !running && !turn.has("SignalWaitOpened") {
        vec![json!({"type": "open_signal_wait", "signal_name": "stop"})]
    } else {
        vec![]
    };
    Step::CompleteAt(commands, point)
}

fn limit_declaration() -> Vec<(String, Value)> {
    vec![(
        "l".into(),
        json!({"signals": ["stop"], "updates": ["bump"], "update_validators": [],
            "update_contracts": [{"name": "bump", "parameters": [{"name": "n", "type": "int"}]}]}),
    )]
}

/// A condition that is true after a number of signals and updates. The first
/// steps of a scenario are its conditions.
struct Condition {
    key: &'static str,
    needs: usize,
    /// What its command carries besides the condition.
    extra: Value,
}

/// The inputs that workflow code has seen.
fn seen_inputs(turn: &Turn) -> usize {
    turn.of("SignalApplied").count() + turn.of("UpdateApplied").count()
}

/// What an SDK sends for its conditions: it opens the ones it hasn't opened,
/// and names the open ones that are true. A cancelled run opens none.
fn condition_commands(turn: &Turn, conditions: &[Condition]) -> Vec<Value> {
    let inputs = seen_inputs(turn);
    let (mut open, mut ended) = (Vec::new(), Vec::new());
    for (index, condition) in conditions.iter().enumerate() {
        let sequence = index + 1;
        let opened = turn.of("ConditionWaitOpened").any(|event| event["payload"]["sequence"] == sequence);
        let over = ["ConditionWaitSatisfied", "TimerFired"].iter()
            .any(|kind| turn.of(kind).any(|event| event["payload"]["sequence"] == sequence));
        if over || !opened && turn.task["cancellation_request"].is_object() {
            continue;
        }
        if !opened {
            let mut command = json!({"type": "open_condition_wait", "condition_key": condition.key});
            command.as_object_mut().unwrap().extend(condition.extra.as_object().unwrap().clone());
            open.push(command);
        }
        if inputs >= condition.needs {
            ended.push(json!({"type": "resolve_condition_wait", "sequence": sequence}));
        }
    }
    open.extend(ended);
    open
}

/// Ends the turn, and the workflow with it once its wait is over.
fn pass(passed: bool, mut steps: Vec<Value>) -> Step {
    if passed {
        steps.push(complete_workflow("passed"));
    }
    Step::Complete(steps)
}

fn member(id: &str, size: usize, index: usize) -> Value {
    json!({"parallel_group_id": format!("{id}:1:{size}"), "parallel_group_kind": "mixed", "parallel_group_base_sequence": 1,
        "parallel_group_size": size, "parallel_group_index": index})
}

fn in_group(frame: Value) -> Value {
    let mut fields = frame.clone();
    fields["parallel_group_path"] = json!([frame]);
    fields
}

/// All of: two inputs or a time limit, one input, a timer.
fn conditions_together(turn: &Turn) -> Step {
    let frame = |index| in_group(member("parallel-calls", 3, index));
    // An update that is refused never comes, so the first one has a limit.
    let mut limited = frame(0);
    limited["timeout_seconds"] = json!(900);
    let conditions = [Condition { key: "both", needs: 2, extra: limited }, Condition { key: "one", needs: 1, extra: frame(1) }];
    let timers: Vec<_> = turn.of("TimerFired").map(|event| event["payload"]["timer_kind"] == "condition_timeout").collect();
    let ended = |inputs: usize| timers.contains(&false) && inputs >= if timers.contains(&true) { 1 } else { 2 };
    let mut commands = condition_commands(turn, &conditions);
    if !turn.has("TimerScheduled") {
        let mut timer = json!({"type": "start_timer", "delay_seconds": 600});
        timer.as_object_mut().unwrap().extend(frame(2).as_object().unwrap().clone());
        commands.push(timer);
    }
    pass(ended(seen_inputs(turn)), commands)
}

/// The main program waits for the update and the signal. The update's handler
/// takes the first message, if it's there.
fn update_takes_message(turn: &Turn) -> Step {
    let late = turn.has("TimerFired");
    let ready = !late && turn.has("UpdateApplied") && !turn.delivered("stop").is_empty();
    let mut commands = Vec::new();
    if !turn.has("ConditionWaitOpened") {
        // An update that is refused never comes.
        commands.push(json!({"type": "open_condition_wait", "condition_key": "both", "timeout_seconds": 900}));
    }
    if ready {
        commands.push(json!({"type": "resolve_condition_wait", "sequence": 1}));
    }
    if ready || late {
        commands.push(complete_workflow("passed"));
    }
    let taken = turn.of("MessageCursorAdvanced").any(|event| event["payload"]["stream_key"] == model::INBOX);
    if !turn.answers().is_empty() && !taken && !turn.delivered(model::STREAM_SIGNAL).is_empty() {
        return Step::CompleteTaking(commands, 1);
    }
    Step::Complete(commands)
}

/// The first of: one input, a timer. The timer's win leaves the condition open.
fn condition_race(turn: &Turn) -> Step {
    let frame = |index: usize, key: &str, kind: &str| {
        let mut entry = member("select-calls", 2, index);
        entry.as_object_mut().unwrap().extend(json!({"parallel_group_mode": "select", "selection_member_key": key, "selection_member_index": index,
            "selection_member_base_sequence": index + 1, "selection_member_size": 1, "selection_member_kind": kind}).as_object().unwrap().clone());
        in_group(entry)
    };
    if turn.has("SelectionResolved") {
        return pass(true, vec![]);
    }
    // A race that is decided when it begins opens only the condition that is true, by itself.
    let decided = seen_inputs(turn) > 0 && !turn.has("TimerScheduled");
    let race = if decided { json!({}) } else { frame(0, "input", "condition") };
    let mut commands = condition_commands(turn, &[Condition { key: "one", needs: 1, extra: race }]);
    if !decided && !turn.has("TimerScheduled") {
        let mut timer = json!({"type": "start_timer", "delay_seconds": 600});
        timer.as_object_mut().unwrap().extend(frame(1, "timer", "timer").as_object().unwrap().clone());
        commands.push(timer);
    }
    pass(seen_inputs(turn) > 0, commands)
}

/// One input or a time limit. The model checks that an input in time comes
/// first (Server #2109).
fn time_limit(turn: &Turn) -> Step {
    limited_conditions(turn, &[Condition { key: super::model::ANY_INPUT, needs: 1, extra: json!({"timeout_seconds": 600}) }])
}

/// A signal or a time limit. The workflow can't read one of the signals.
fn unfit_signal(turn: &Turn) -> Step {
    let values = turn.delivered("stop");
    if values.iter().any(|value| value == "unfit") {
        let applied: Vec<&Value> = turn.of("SignalApplied").map(|event| &event["payload"]["signal_id"]).collect();
        let place = turn.of("SignalReceived").filter(|event| applied.contains(&&event["payload"]["signal_id"])).zip(&values).find(|(_, value)| *value == "unfit");
        return Step::Unfit(place.and_then(|(event, _)| event["sequence"].as_i64()).unwrap_or(0));
    }
    let wait = json!({"type": "open_signal_wait", "signal_name": "stop", "timeout_seconds": 600});
    pass(!values.is_empty() || turn.has("TimerFired"), if turn.has("SignalWaitOpened") { vec![] } else { vec![wait] })
}

/// The same, while a later condition of another branch is open too.
fn older_condition(turn: &Turn) -> Step {
    limited_conditions(turn, &[Condition { key: super::model::ANY_INPUT, needs: 1, extra: json!({"timeout_seconds": 600}) },
        Condition { key: "both", needs: 2, extra: json!({}) }])
}

/// The workflow waits for the first condition. A cancellation is delivered
/// there, unless the same task ends the wait.
fn limited_conditions(turn: &Turn, conditions: &[Condition]) -> Step {
    if turn.has("CooperativeCancellationDelivered") || turn.calls.iter().any(|call| call["delivered"] == true) {
        return cleanup_then_complete(turn);
    }
    let passed = turn.has("TimerFired") || seen_inputs(turn) > 0;
    if !passed && let Some(request_id) = turn.task["cancellation_request"]["request_id"].as_str().filter(|_| turn.calls.is_empty()) {
        return Step::Call("deliver-cancellation", json!({"request_id": request_id, "sequence": 1, "call_kind": "condition"}));
    }
    pass(passed, condition_commands(turn, conditions))
}

/// A side effect, then a scope with a signal wait in it. An SDK checkpoints
/// the side effect before it opens the scope, so a cancellation requested
/// before or during the turn meets the checkpoint first (Server #2085). It is
/// delivered at the wait and one cleanup activity follows.
fn cancelled_scope_prefix(turn: &Turn) -> Step {
    if turn.has("CancellationScopeDelivered") || turn.calls.iter().any(|call| call["delivered"] == true) {
        return cleanup_then_complete(turn);
    }
    if !turn.has("SideEffectRecorded") && !turn.calls.iter().any(|call| call["checkpointed"] == true) {
        return Step::Call("cancellation-scopes/checkpoint", json!({"checkpoint_id": "prefix", "start_sequence": 1,
            "commands": [{"type": "record_side_effect", "result": envelope(Payload::Long(1))}]}));
    }
    let opened = turn.of("CancellationScopeOpened").next().map(|event| event["payload"]["scope_id"].clone());
    let Some(scope) = opened.or_else(|| turn.calls.iter().find(|call| call["opened"] == true).map(|call| call["scope_id"].clone())) else {
        return Step::Call("cancellation-scopes/open", json!({"sequence": 2, "parent_scope_id": "root", "shield_parent": false}));
    };
    if !turn.delivered("stop").is_empty() {
        return Step::Complete(vec![complete_workflow("signalled")]);
    }
    if let Some(event) = turn.of("CancellationScopeRequested").next() {
        let at = json!({"scope_id": scope, "request_id": event["payload"]["request_id"], "sequence": 3, "call_kind": "signal"});
        let prepared = turn.calls.iter().any(|call| call["prepared"] == true);
        return Step::Call(if prepared { "cancellation-scopes/deliver" } else { "cancellation-scopes/prepare" }, at);
    }
    // The scope took the request as it opened. This turn's history was read
    // before that, so the next one delivers.
    if turn.has("SignalWaitOpened") || turn.task["cancellation_request"].is_object() {
        return Step::Complete(vec![]);
    }
    Step::Complete(vec![json!({"type": "open_signal_wait", "signal_name": "stop", "cancellation_scope_id": scope})])
}

/// A child on a queue of its own, then an activity, both with
/// `wait_cancellation_completed`. A cancellation is delivered at the one the
/// run waits for, once that has stopped, and one cleanup activity follows.
fn cancelled_child(turn: &Turn) -> Step {
    if turn.has("CooperativeCancellationDelivered") || turn.calls.iter().any(|call| call["delivered"] == true) {
        return cleanup_then_complete(turn);
    }
    let requested = turn.of("CooperativeCancellationRequested").next().and_then(|event| event["sequence"].as_i64()).unwrap_or(i64::MAX);
    // A step that ended before the request stays done; the request meets the next one.
    let over = |ended: Option<&Value>| ended.is_some_and(|event| event["sequence"].as_i64().is_some_and(|at| at < requested));
    let long = outcome(turn, "long");
    let child = turn.history.iter().find(|event| model::CHILD_ENDED.contains(&event["event_type"].as_str().unwrap_or_default()));
    if over(long) {
        return Step::Complete(vec![complete_workflow("done")]);
    }
    if let Some(request) = turn.task["cancellation_request"]["request_id"].as_str() {
        if !turn.calls.is_empty() {
            // Not delivered yet: the end of the activity or child wakes the run.
            return Step::Complete(vec![]);
        }
        let (sequence, kind) = if over(child) { (2, "activity") } else { (1, "child") };
        return Step::Call("deliver-cancellation", json!({"request_id": request, "sequence": sequence, "call_kind": kind}));
    }
    Step::Complete(if !turn.has("ChildRunStarted") {
        vec![json!({"type": "start_child_workflow", "workflow_type": model::CHILD_TYPE, "queue": model::CHILD_QUEUE,
            "arguments": envelope(Payload::Array(vec![])), "cancellation_policy": "wait_cancellation_completed"})]
    } else if child.is_some() && !turn.has("ActivityScheduled") {
        vec![schedule("long", json!({"cancellation_policy": "wait_cancellation_completed", "start_to_close_timeout": 900}))]
    } else {
        vec![]
    })
}

/// Starts a wait and goes on: a scope opens while it's open, with an activity
/// in it (sdk-rust#728). The checkpoint before the scope opens the wait. The
/// run completes once the activity and the wait have ended.
fn scope_behind_wait(turn: &Turn) -> Step {
    let signalled = !turn.delivered("stop").is_empty();
    let waits = turn.has("SignalWaitOpened") || turn.has("ConditionWaitOpened");
    if !waits && !turn.calls.iter().any(|call| call["checkpointed"] == true) {
        // A signal from before the first task has no wait, so this waits for its time limit.
        let wait = if signalled {
            json!({"type": "open_condition_wait", "condition_key": "never", "timeout_seconds": 600})
        } else {
            json!({"type": "open_signal_wait", "signal_name": "stop", "timeout_seconds": 600})
        };
        return Step::Call("cancellation-scopes/checkpoint", json!({"checkpoint_id": "prefix", "start_sequence": 1, "commands": [wait]}));
    }
    let opened = turn.of("CancellationScopeOpened").next().map(|event| event["payload"]["scope_id"].clone());
    let Some(scope) = opened.or_else(|| turn.calls.iter().find(|call| call["opened"] == true).map(|call| call["scope_id"].clone())) else {
        return Step::Call("cancellation-scopes/open", json!({"sequence": 2, "parent_scope_id": "root", "shield_parent": false}));
    };
    if !turn.has("ActivityScheduled") {
        return Step::Complete(vec![schedule("act", json!({"start_to_close_timeout": 300, "cancellation_scope_id": scope}))]);
    }
    let ended = turn.has("TimerFired") || signalled && turn.has("SignalWaitOpened");
    Step::Complete(if ended && outcome(turn, "act").is_some() { vec![complete_workflow("both")] } else { vec![] })
}

/// Everything at once: an activity with retry and a timer, a `note` handler,
/// updates, and completion once `stop`, the activity and the timer are done.
fn mixed(turn: &Turn) -> Step {
    let mut commands = Vec::new();
    if !turn.has("ActivityScheduled") {
        commands
            .push(schedule("act", json!({"start_to_close_timeout": 90, "retry_policy": {"max_attempts": 2, "backoff_seconds": [300]}})));
        commands.push(json!({"type": "start_timer", "delay_seconds": 900}));
    } else if !turn.delivered("stop").is_empty() && outcome(turn, "act").is_some() && turn.has("TimerFired") {
        commands.push(complete_workflow(&format!("notes:{}", turn.delivered("note").len())));
    }
    Step::Complete(commands)
}
