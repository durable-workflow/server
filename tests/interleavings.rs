//! Interleaving explorer (durable-workflow/.github#823, item 3).
//!
//! Drives an in-process Native Server through generated orderings of worker
//! steps, external events and clock moves, and checks protocol invariants
//! after every step and at quiescence. See `docs/interleaving-explorer.md`.
//!
//! - `cargo test --test interleavings` runs the fast tier.
//! - `DW_EXPLORER_TIER=deep` runs the deep tier; `DW_EXPLORER_SCENARIO`
//!   picks scenarios (comma-separated), and `DW_EXPLORER_SHARD` the ones
//!   this job runs of those; `DW_EXPLORER_SEED` changes the walk seeds.
//! - `DW_EXPLORER_CLOCKS=3000` explores two Servers on one database. The one
//!   that hands out tasks has a clock that is so many milliseconds ahead of
//!   the one that gets everything else.
//! - `DW_EXPLORER_STATES`, `DW_EXPLORER_WALKS` and `DW_EXPLORER_SCALE`
//!   (percent) change the budgets; `DW_EXPLORER_SKIP` turns invariants off
//!   by name, to look past a known finding.
//! - `DW_EXPLORER_REPLAY='<scenario>:<step>,<step>,...'` replays one
//!   reported ordering with every exchange printed (the `replay` test).
//!   With `DW_EXPLORER_REPEAT=<n>` it runs the steps n times and compares the
//!   states they reach.
#![cfg(debug_assertions)]

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use durable_workflow_server::codec::{Value as Payload, ValueCodec};
use serde_json::{Value, json};
use tower::ServiceExt;

#[path = "execution/yaml_subset.rs"]
mod yaml_subset;
#[path = "execution/published_schemas.rs"]
#[allow(dead_code)] // the explorer reaches the checker, not every helper
mod published_schemas;
/// The explorer reaches only some of the routes the allowances name.
const AUDIT_SCHEMA_ALLOWANCES: bool = false;

#[path = "interleavings/explore.rs"]
mod explore;
#[path = "interleavings/harness.rs"]
mod harness;
#[path = "interleavings/model.rs"]
mod model;
#[path = "interleavings/scenarios.rs"]
mod scenarios;
#[path = "interleavings/temporary_files.rs"]
mod temporary_files;

/// Worker liveness is not what the explorer explores: the clock jumps by
/// minutes, which a real worker spans with heartbeats every ten seconds, so
/// registrations stay fresh for a day. Set before `main`, while the process
/// has one thread; a value already in the environment is kept.
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_vendor = "apple", unsafe(link_section = "__DATA,__mod_init_func"))]
static FRESH_REGISTRATIONS: extern "C" fn() = {
    extern "C" fn fresh() {
        if std::env::var_os("DW_WORKER_STALE_AFTER_SECONDS").is_none() {
            // SAFETY: this runs from the loader's initializer list, before
            // `main` and before any other thread exists.
            unsafe { std::env::set_var("DW_WORKER_STALE_AFTER_SECONDS", "86400") };
        }
    }
    fresh
};

/// One process explores at a time: the simulated clock is process-wide.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn deep() -> bool {
    std::env::var("DW_EXPLORER_TIER").is_ok_and(|tier| tier == "deep")
}

fn number(name: &str) -> Option<usize> {
    std::env::var(name).ok().and_then(|value| value.trim().parse().ok())
}

#[test]
fn every_scenario_keeps_its_invariants_in_every_explored_ordering() {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // An empty setting (a blank workflow input) is no setting.
    let setting = |name: &str| std::env::var(name).ok().filter(|value| !value.trim().is_empty());
    let names = |name: &str| {
        let names: Vec<String> = setting(name)?.split(',').map(|name| name.trim().to_owned()).collect();
        for wanted in &names {
            assert!(scenarios::SCENARIOS.iter().any(|scenario| scenario.name == wanted), "{name} names an unknown scenario {wanted:?}");
        }
        Some(names)
    };
    let (only, shard) = (names("DW_EXPLORER_SCENARIO"), names("DW_EXPLORER_SHARD"));
    let seed = setting("DW_EXPLORER_SEED")
        .map(|seed| {
            let seed = seed.trim();
            match seed.strip_prefix("0x") {
                Some(hex) => u64::from_str_radix(hex, 16).expect("DW_EXPLORER_SEED"),
                None => seed.parse().expect("DW_EXPLORER_SEED"),
            }
        })
        .unwrap_or(0x0823_1946_1947_1968);
    let tier = if deep() { "deep" } else { "fast" };
    let mut found = Vec::new();
    let mut coverage = Vec::new();
    let started = std::time::Instant::now();
    let chosen: Vec<_> = scenarios::SCENARIOS.iter()
        .filter(|scenario| [&only, &shard].iter().all(|names| names.as_ref().is_none_or(|names| names.iter().any(|name| name == scenario.name))))
        .collect();
    // The deep tier says each minute how far it is, and its jobs have few scenarios.
    if chosen.len() > 1 && !deep() {
        return each_in_its_own_process(chosen.iter().map(|scenario| scenario.name).collect());
    }
    for scenario in chosen {
        // `DW_EXPLORER_SCALE` (percent) shrinks or grows every scenario's
        // budget, for a slower database.
        let scale = |budget: usize| budget * number("DW_EXPLORER_SCALE").unwrap_or(100) / 100;
        let budget = explore::Budget {
            states: number("DW_EXPLORER_STATES").unwrap_or_else(|| scale(if deep() { scenario.states.1 } else { scenario.states.0 })),
            walks: number("DW_EXPLORER_WALKS").unwrap_or_else(|| scale(if deep() { scenario.walks.1 } else { scenario.walks.0 })),
            walk_steps: if deep() { 40 } else { 24 },
            seed,
        };
        let summary = explore::block_on(move || explore::explore(scenario, budget));
        eprintln!(
            "interleavings {tier} {} on {}: {} states to depth {}, {} walks, {} executions, {:.1}s, {} finding(s)",
            summary.scenario,
            harness::backend(),
            summary.states,
            summary.depth,
            summary.walks,
            summary.executions,
            summary.elapsed.as_secs_f64(),
            summary.found.len()
        );
        coverage.push(summary.coverage());
        found.extend(summary.found);
    }
    eprintln!("\n{}\n", coverage.join("\n"));
    eprintln!("interleavings {tier}: {:.1}s in all, walk seed {seed:#x}", started.elapsed().as_secs_f64());
    let reports: Vec<String> = found.iter().map(explore::report).collect();
    for report in &reports {
        eprintln!("\nFAIL {report}");
    }
    assert!(reports.is_empty(), "{} invariant(s) broken:\n\n{}", reports.len(), reports.join("\n\n"));
}

/// Runs the test above once for each scenario, as many side by side as there
/// are CPUs. The simulated clock is process-wide, so each needs a process.
fn each_in_its_own_process(names: Vec<&'static str>) {
    let program = std::env::current_exe().unwrap();
    let left = std::sync::Mutex::new(names.into_iter());
    let failed = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|threads| {
        for _ in 0..std::thread::available_parallelism().map_or(1, usize::from) {
            threads.spawn(|| {
                loop {
                    let Some(name) = left.lock().unwrap().next() else { return };
                    let run = std::process::Command::new(&program)
                        .args(["--exact", "every_scenario_keeps_its_invariants_in_every_explored_ordering", "--nocapture"])
                        .env("DW_EXPLORER_SCENARIO", name)
                        .output()
                        .unwrap();
                    let output = String::from_utf8_lossy(&run.stderr).into_owned();
                    eprintln!("{output}");
                    if !run.status.success() {
                        failed.lock().unwrap().push(format!("{name}, {}:\n{output}", run.status));
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    assert!(failed.is_empty(), "{} scenario(s) failed:\n\n{}", failed.len(), failed.join("\n\n"));
}

/// `<scenario>:<step>,<step>,...`
fn ordering(spec: &str) -> (&'static model::Scenario, Vec<model::Action>) {
    let (name, steps) = spec.split_once(':').unwrap_or((spec, ""));
    let scenario = scenarios::SCENARIOS.iter().find(|scenario| scenario.name == name).expect("the name of a scenario");
    let actions = steps
        .split(',')
        .filter(|step| !step.is_empty())
        .map(|step| scenario.parse(step).unwrap_or_else(|| panic!("unknown step {step:?}")))
        .collect();
    (scenario, actions)
}

/// Orderings that broke an invariant once and that the fast tier's search
/// doesn't reach.
const FOUND: [(&str, &str); 3] = [
    ("Server #2165", "cancel-child-update:start,register[u],poll-workflow,turn-step,fail-child,poll-workflow,turn-step,\
        poll-activity,cancel,poll-workflow,turn-step,complete-activity"),
    ("Server #2247 (30s)", "cancel-given-up:register[s],start,poll-workflow,cancel:30s,expire-silent-lease,\
        poll-workflow,turn-step,turn-step,poll-activity,complete-activity,poll-workflow,turn-step"),
    ("Server #2247 (60s)", "cancel-given-up:register[s],start,poll-workflow,cancel:60s,expire-silent-lease,\
        poll-workflow,turn-step,turn-step,poll-activity,complete-activity,poll-workflow,turn-step"),
];

#[test]
fn orderings_that_once_failed_stay_right() {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for (issue, spec) in FOUND {
        let (scenario, actions) = ordering(spec);
        let steps = actions.len();
        let (taken, result) = explore::block_on(move || explore::replay(scenario, actions, false));
        assert_eq!(taken.len(), steps, "{issue}: a step can't be taken any more: {}", scenario.trace(&taken));
        if let Err((failure, diagnosis)) = result {
            panic!("{issue}: [{}] {}\n{diagnosis}", failure.invariant, failure.message);
        }
    }
}

#[test]
fn replay() {
    let Ok(spec) = std::env::var("DW_EXPLORER_REPLAY") else { return };
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (scenario, actions) = ordering(&spec);
    // `DW_EXPLORER_REPEAT=<n>`: do these steps always reach the same state?
    if let Some(times) = number("DW_EXPLORER_REPEAT") {
        let mut reached: Vec<(Vec<String>, usize)> = Vec::new();
        for _ in 0..times {
            let steps = actions.clone();
            let state = explore::block_on(move || explore::reached(scenario, steps));
            match reached.iter_mut().find(|(known, _)| *known == state) {
                Some((_, count)) => *count += 1,
                None => reached.push((state, 1)),
            }
        }
        for (state, count) in &reached {
            let difference = explore::difference(&reached[0].0, state).unwrap_or_else(|| "the first state".into());
            eprintln!("{count} of {times} on {}: {difference}", harness::backend());
        }
        assert_eq!(reached.len(), 1, "the same steps reached several states");
        return;
    }
    let (taken, result) = explore::block_on(move || explore::replay(scenario, actions, true));
    eprintln!("replayed {}: {}", scenario.name, scenario.trace(&taken));
    if let Err((failure, diagnosis)) = result {
        panic!("[{}] {}\n{diagnosis}", failure.invariant, failure.message);
    }
}

/// Server #1989: a query after the simulated clock moves past a timer is
/// answered once the worker takes the turn the timer made ready.
#[test]
fn a_query_after_the_clock_moves_is_answered() {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    answers_the_query("register[s+q+u],start,poll-workflow,turn-step,advance-clock,query:state");
}

/// An activity ends and a timer fires before the next turn, which takes both
/// and completes the run. The task of the second wake ends with the run, so
/// it doesn't hold a query of the closed run.
#[test]
fn a_query_of_a_run_that_closed_before_its_last_wake_is_answered() {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let closed = "register[s+q+u],start,signal:stop=now,poll-workflow,turn-step,poll-activity,complete-activity,advance-clock,poll-workflow,turn-step";
    answers_the_query(&format!("{closed},query:state"));
    let scenario = mixed();
    let actions = closed.split(',').map(|step| scenario.parse(step).unwrap()).collect();
    let state = explore::block_on(move || explore::reached(scenario, actions));
    assert!(!state.iter().any(|part| part.starts_with("pending_workflow_tasks")), "{state:#?}");
}

fn mixed() -> &'static model::Scenario {
    scenarios::SCENARIOS.iter().find(|scenario| scenario.name == "mixed").expect("the mixed scenario")
}

fn answers_the_query(steps: &str) {
    let scenario = mixed();
    let actions: Vec<model::Action> =
        steps.split(',').map(|step| scenario.parse(step).unwrap_or_else(|| panic!("unknown step {step:?}"))).collect();
    let (_, result) = explore::block_on(move || explore::replay(scenario, actions, false));
    if let Err((failure, diagnosis)) = result {
        panic!("[{}] {}\n{diagnosis}", failure.invariant, failure.message);
    }
}

/// An activity's timeout is explored on both sides of a lease's end: while a
/// worker still holds the workflow task, and after its lease is over.
#[test]
fn an_activity_times_out_before_and_after_a_lease_ends() {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let scenario = scenarios::SCENARIOS.iter().find(|scenario| scenario.name == "activity-signal").expect("the activity-signal scenario");
    let held = "register[s],start,poll-workflow,turn-step,poll-activity,signal:stop=now,poll-workflow";
    for (steps, task) in [
        (format!("{held},expire-lease,poll-workflow,activity-timeout"), "pending_workflow_tasks \"leased\""),
        (format!("{held},activity-timeout"), "pending_workflow_tasks \"ready\""),
    ] {
        let actions: Vec<model::Action> = steps
            .split(',')
            .map(|step| scenario.parse(step).unwrap_or_else(|| panic!("unknown step {step:?}")))
            .collect();
        let state = explore::block_on(move || explore::reached(scenario, actions));
        assert!(state.iter().any(|part| part.starts_with(task)), "{steps}: {state:#?}");
        assert!(!state.iter().any(|part| part.starts_with("pending_activities \"act\"/\"running\"")), "{steps}: {state:#?}");
    }
}

/// The search itself: a planted bug that only an ordering with two clock
/// steps in a row, and more steps after them, reaches.
#[test]
fn the_breadth_first_search_finds_a_planted_bug_behind_two_early_clock_steps() {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let budget = explore::Budget { states: 120, walks: 0, walk_steps: 0, seed: 0 };
    let summary = explore::block_on(move || explore::explore(&scenarios::PLANTED, budget));
    let coverage = summary.coverage();
    let found = summary.found.iter().find(|found| found.invariant == "turn-accepted").unwrap_or_else(|| panic!("not found; {coverage}"));
    assert!(found.how.starts_with("breadth-first search"), "{}", found.how);
    let clock = found.original.iter().filter(|action| **action == model::Action::AdvanceClock).count();
    assert_eq!(clock, 2, "{}", scenarios::PLANTED.trace(&found.original));
    let others: Vec<String> = summary.found.iter().filter(|other| other.invariant != "turn-accepted")
        .map(|other| format!("[{}] {} after {}\n{}", other.invariant, other.message, scenarios::PLANTED.trace(&other.shrunk), other.diagnosis)).collect();
    assert!(others.is_empty() && summary.diverged == 0, "{}\n{coverage}", others.join("\n"));
    assert!(summary.steps["advance-clock"].early > 0, "{coverage}");
}

/// A prefix that doesn't reach the state it reached before is a finding, not
/// a quiet gap in the search.
#[test]
fn a_prefix_that_replays_differently_is_reported() {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let steps = vec![model::Action::Register(0), model::Action::Send(0), model::Action::PollWorkflow];
    let failure = explore::block_on(move || explore::replayed_from(&scenarios::PLANTED, steps, vec!["another state".to_owned()])).expect("another state is reported");
    assert_eq!(failure.invariant, explore::REPLAYED, "{}", failure.message);
}

/// The nightly run splits the scenarios over jobs: together they run all, and
/// of a scenario with two jobs, one runs the search and one the walks. On
/// SQLite, those with a cancellation run again with two clocks.
#[test]
fn the_nightly_jobs_cover_every_scenario() {
    let workflow = include_str!("../.github/workflows/interleavings-nightly.yml");
    let mut sharded = std::collections::BTreeMap::<&str, Vec<(&str, &str)>>::new();
    // Each job: its database, its scenarios and the half it leaves out.
    let mut jobs: Vec<(&str, &str, [bool; 2])> = Vec::new();
    let mut database = "";
    for line in workflow.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix("- database: ") {
            database = name;
            jobs.push((name, "", [true; 2]));
        } else if let Some(job) = jobs.last_mut() {
            match line {
                "states: \"0\"" => job.2[0] = false,
                "walks: \"0\"" => job.2[1] = false,
                "clocks: \"3000\"" if database == "sqlite" => job.0 = "sqlite, two clocks",
                _ => job.1 = line.strip_prefix("scenarios: ").unwrap_or(job.1),
            }
        }
    }
    for (database, names, [search, walks]) in jobs {
        for name in names.split(',') {
            let halves = [(search, "search"), (walks, "walks")].into_iter().filter(|(runs, _)| *runs);
            sharded.entry(database).or_default().extend(halves.map(|(_, half)| (name, half)));
        }
    }
    let mut every: Vec<(&str, &str)> =
        scenarios::SCENARIOS.iter().flat_map(|scenario| [(scenario.name, "search"), (scenario.name, "walks")]).collect();
    every.sort_unstable();
    let mut cancelled = every.clone();
    cancelled.retain(|(name, _)| ["cancel", "scope"].iter().any(|word| name.contains(word)));
    for database in ["sqlite", "postgres", "mysql", "mariadb", "sqlite, two clocks"] {
        let mut names = sharded.remove(database).unwrap_or_default();
        names.sort_unstable();
        assert_eq!(&names, if database.ends_with("two clocks") { &cancelled } else { &every }, "{database}");
    }
}

#[test]
fn every_step_label_parses_back() {
    for scenario in scenarios::SCENARIOS.iter() {
        let mut actions: Vec<model::Action> = (0..scenario.declarations.len() as u8).map(model::Action::Register).collect();
        actions.extend((0..scenario.events.len() as u8).map(model::Action::Send));
        actions.extend([
            model::Action::PollWorkflow,
            model::Action::TurnStep,
            model::Action::ExpireLease,
            model::Action::ExpireSilentLease,
            model::Action::AdvanceClock,
        ]);
        for action in actions {
            assert_eq!(scenario.parse(&scenario.label(action)), Some(action), "{}", scenario.name);
        }
    }
}

/// Server #1991, #2054 on the simulated clock: a scope delivery held for an
/// activity whose worker never answers wakes once the cleanup time is over,
/// with one workflow task however many maintenance ticks follow, and succeeds.
#[test]
fn a_held_scope_delivery_wakes_once_when_the_simulated_clock_passes_its_cleanup_time() {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    explore::block_on(|| async {
        let mut server = harness::Server::open(true).await;
        let worker = json!({"worker_id": "sim-worker", "task_queue": "sim", "runtime": "external",
            "supported_workflow_types": ["sim.scope"], "supported_activity_types": ["long"],
            "sdk_version": "interleavings", "capabilities": ["cooperative_cancellation", "activity_cancellation_acknowledgement"],
            "capability_manifest": {"local_activities": {"supported": false}, "worker_sessions": {"supported": false},
                "sticky_execution": {"supported": false}},
            "workflow_command_contracts": {"sim.scope": {}}});
        let (status, registered) = server.call("POST", "/api/worker/register", worker).await;
        assert_eq!(status, StatusCode::CREATED, "{registered}");
        let token = registered["registration_token"].clone();
        let poll = |kind: &str| (format!("/api/worker/{kind}-tasks/poll"), json!({"worker_id": "sim-worker", "task_queue": "sim",
            "timeout_seconds": 0, "registration_token": token}));
        let fence = |task: &Value, extra: Value| {
            let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"],
                "registration_token": token});
            body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            body
        };
        let route = |task: &Value, path: &str| format!("/api/worker/workflow-tasks/{}/{path}", task["task_id"].as_str().unwrap());
        let (status, started) = server.call("POST", "/api/workflows", json!({"workflow_id": "sim-scope", "workflow_type": "sim.scope",
            "task_queue": "sim", "input": harness::envelope(Payload::Array(vec![]))})).await;
        assert_eq!(status, StatusCode::CREATED, "{started}");

        let (path, body) = poll("workflow");
        let first = server.call("POST", &path, body.clone()).await.1["task"].clone();
        let (status, opened) = server.call("POST", &route(&first, "cancellation-scopes/open"),
            fence(&first, json!({"sequence": 1, "parent_scope_id": "root"}))).await;
        assert_eq!(status, StatusCode::OK, "{opened}");
        let scope = opened["scope_id"].clone();
        let (status, completed) = server.call("POST", &route(&first, "complete"), fence(&first, json!({"commands": [
            {"type": "schedule_activity", "activity_type": "long", "queue": "sim", "cancellation_scope_id": scope,
                "cancellation_policy": "wait_cancellation_completed", "start_to_close_timeout": 900,
                "arguments": harness::envelope(Payload::Array(vec![]))},
            {"type": "start_timer", "delay_seconds": 10}]}))).await;
        assert_eq!(status, StatusCode::OK, "{completed}");
        let (activity_path, activity_body) = poll("activity");
        let leased = server.call("POST", &activity_path, activity_body).await.1["task"].clone();
        assert!(leased.is_object(), "the activity starts, and its worker then never answers");
        server.advance(11).await;
        let fired = server.call("POST", &path, body.clone()).await.1["task"].clone();
        let (status, requested) = server.call("POST", &route(&fired, "complete"), fence(&fired, json!({"commands": [
            {"type": "request_scope_cancellation", "scope_id": scope, "cleanup_timeout_seconds": 30}]}))).await;
        assert_eq!(status, StatusCode::OK, "{requested}");

        let delivering = server.call("POST", &path, body.clone()).await.1["task"].clone();
        let request = delivering["history_events"].as_array().unwrap().iter()
            .find(|event| event["event_type"] == "ScopeCancellationRequested").unwrap()["payload"]["request_id"].clone();
        let at = json!({"scope_id": scope, "request_id": request, "sequence": 2, "call_kind": "activity"});
        let (status, prepared) = server.call("POST", &route(&delivering, "cancellation-scopes/prepare"), fence(&delivering, at.clone())).await;
        assert_eq!(status, StatusCode::OK, "{prepared}");
        let (status, held) = server.call("POST", &route(&delivering, "cancellation-scopes/deliver"), fence(&delivering, at.clone())).await;
        assert_eq!((status, &held["reason"]), (StatusCode::OK, &json!("cancellation_scope_activity_stop_not_acknowledged")), "{held}");
        let waiting = json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting for the stop"}});
        let (status, ended) = server.call("POST", &route(&delivering, "fail"), fence(&delivering, waiting.clone())).await;
        assert_eq!((status, &ended["next_task_id"]), (StatusCode::OK, &Value::Null), "{ended}");

        server.advance(20).await;
        assert!(server.call("POST", &path, body.clone()).await.1["task"].is_null(), "nothing wakes the run within its cleanup time");
        server.advance(20).await;
        server.tick().await;
        let woken = server.call("POST", &path, body.clone()).await.1["task"].clone();
        assert_eq!((&woken["resume_source_kind"], &woken["workflow_command_id"]),
            (&json!("activity_cancellation_acknowledged"), &request), "{woken}");
        // The Server has written down the stop, so the delivery goes through.
        let (status, delivered) = server.call("POST", &route(&woken, "cancellation-scopes/deliver"), fence(&woken, at)).await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
        let (status, ended) = server.call("POST", &route(&woken, "complete"), fence(&woken, json!({"commands": [
            {"type": "complete_workflow", "result": harness::envelope(Payload::Long(1))}]}))).await;
        assert_eq!((status, &ended["run_status"]), (StatusCode::OK, &json!("completed")), "{ended}");
        for _ in 0..3 {
            server.advance(600).await;
            server.tick().await;
            assert!(server.call("POST", &path, body.clone()).await.1["task"].is_null(), "nothing is left to do");
        }
        assert_eq!(server.server_error, None);
        server.close().await;
    });
}

/// The first deep nightly's timer-signal finding (Server #1997): a keyed
/// signal refused because the run has closed is refused the same way when it
/// is repeated, with no new history. Only an accepted command reserves its
/// key (Server #934), so the repeat's command is a new one.
#[test]
fn a_refused_keyed_signal_is_refused_the_same_way_again() {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let scenario = scenarios::SCENARIOS.iter().find(|scenario| scenario.name == "timer-signal").expect("the timer-signal scenario");
    let actions: Vec<model::Action> = "register[s],start,poll-workflow,turn-step,advance-clock,poll-workflow,turn-step,signal:stop=now"
        .split(',')
        .map(|step| scenario.parse(step).unwrap_or_else(|| panic!("unknown step {step:?}")))
        .collect();
    let (_, result) = explore::block_on(move || explore::replay(scenario, actions, false));
    if let Err((failure, diagnosis)) = result {
        panic!("[{}] {}\n{diagnosis}", failure.invariant, failure.message);
    }
}

// A scenario that fails before its first step, for example because the
// database isn't there, has explored nothing.
#[test]
fn coverage_says_what_a_failure_left_unexplored() {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let budget = explore::Budget { states: 1, walks: 0, walk_steps: 0, seed: 0 };
    let mut summary = explore::block_on(move || explore::explore(&scenarios::PLANTED, budget));
    assert!(!summary.coverage().contains("nothing was explored"), "{}", summary.coverage());
    (summary.states, summary.failed, summary.waiting) = (1, 1, 0);
    let coverage = summary.coverage();
    assert!(coverage.contains(" 0 orderings reached a new state") && coverage.contains("nothing was explored: 1 orderings ended"), "{coverage}");
    (summary.states, summary.failed) = (5, 2);
    let coverage = summary.coverage();
    assert!(coverage.contains(" 3 orderings reached") && !coverage.contains("every reachable state seen"), "{coverage}");
    (summary.states, summary.failed) = (5, 0);
    assert!(summary.coverage().contains("every reachable state seen"), "{}", summary.coverage());
}
