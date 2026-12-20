//! Interleaving explorer (durable-workflow/.github#823, item 3).
//!
//! Drives an in-process Native Server through generated orderings of worker
//! steps, external events and clock moves, and checks protocol invariants
//! after every step and at quiescence. See `docs/interleaving-explorer.md`.
//!
//! - `cargo test --test interleavings` runs the fast tier.
//! - `DW_EXPLORER_TIER=deep` runs the deep tier; `DW_EXPLORER_SCENARIO`
//!   picks one scenario; `DW_EXPLORER_SEED` changes the walk seeds.
//! - `DW_EXPLORER_STATES`, `DW_EXPLORER_WALKS` and `DW_EXPLORER_SCALE`
//!   (percent) change the budgets; `DW_EXPLORER_SKIP` turns invariants off
//!   by name, to look past a known finding.
//! - `DW_EXPLORER_REPLAY='<scenario>:<step>,<step>,...'` replays one
//!   reported ordering with every exchange printed (the `replay` test).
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
    let only = setting("DW_EXPLORER_SCENARIO");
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
    let started = std::time::Instant::now();
    for scenario in scenarios::SCENARIOS.iter() {
        if only.as_deref().is_some_and(|only| only != scenario.name) {
            continue;
        }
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
        found.extend(summary.found);
    }
    eprintln!("interleavings {tier}: {:.1}s in all, walk seed {seed:#x}", started.elapsed().as_secs_f64());
    let reports: Vec<String> = found.iter().map(explore::report).collect();
    for report in &reports {
        eprintln!("\nFAIL {report}");
    }
    assert!(reports.is_empty(), "{} invariant(s) broken:\n\n{}", reports.len(), reports.join("\n\n"));
}

#[test]
fn replay() {
    let Ok(spec) = std::env::var("DW_EXPLORER_REPLAY") else { return };
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (name, steps) = spec.split_once(':').unwrap_or((spec.as_str(), ""));
    let scenario = scenarios::SCENARIOS.iter().find(|scenario| scenario.name == name).expect("DW_EXPLORER_REPLAY names a scenario");
    let actions: Vec<model::Action> = steps
        .split(',')
        .filter(|step| !step.is_empty())
        .map(|step| scenario.parse(step).unwrap_or_else(|| panic!("unknown step {step:?}")))
        .collect();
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
    let scenario = scenarios::SCENARIOS.iter().find(|scenario| scenario.name == "mixed").expect("the mixed scenario");
    let actions: Vec<model::Action> = "register[s+q+u],start,poll-workflow,turn-step,advance-clock,query:state"
        .split(',')
        .map(|step| scenario.parse(step).unwrap_or_else(|| panic!("unknown step {step:?}")))
        .collect();
    let (_, result) = explore::block_on(move || explore::replay(scenario, actions, false));
    if let Err((failure, diagnosis)) = result {
        panic!("[{}] {}\n{diagnosis}", failure.invariant, failure.message);
    }
}

#[test]
fn every_step_label_parses_back() {
    for scenario in scenarios::SCENARIOS.iter() {
        let mut actions: Vec<model::Action> = (0..scenario.declarations.len() as u8).map(model::Action::Register).collect();
        actions.extend((0..scenario.events.len() as u8).map(model::Action::Send));
        actions.extend([model::Action::PollWorkflow, model::Action::TurnStep, model::Action::AdvanceClock]);
        for action in actions {
            assert_eq!(scenario.parse(&scenario.label(action)), Some(action), "{}", scenario.name);
        }
    }
}
