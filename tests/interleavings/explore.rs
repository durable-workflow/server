//! Breadth-first exploration with state hashing, seeded random walks,
//! shrinking and replay.

use super::*;
use model::{Action, Failure, Scenario, World, fail};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// SplitMix64, as `deterministic_simulation` uses.
#[derive(Clone)]
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }
    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub(crate) fn below(&mut self, bound: usize) -> usize {
        if bound <= 1 { 0 } else { (self.next_u64() % bound as u64) as usize }
    }
}

/// A broken invariant with the execution that broke it.
#[derive(Clone)]
pub(crate) struct Found {
    pub(crate) scenario: &'static str,
    pub(crate) invariant: &'static str,
    pub(crate) message: String,
    /// The explicit steps before the drain, as first found.
    pub(crate) original: Vec<Action>,
    /// The same, shrunk.
    pub(crate) shrunk: Vec<Action>,
    /// How it was found: search depth or walk seed.
    pub(crate) how: String,
    pub(crate) diagnosis: String,
}

/// What one execution saw.
struct Outcome {
    /// Fingerprint and enabled actions of the state the prefix reached;
    /// `None` when the state was seen before.
    expanded: Expanded,
    prefix: Vec<Action>,
    failure: Option<(Failure, String)>,
    /// The explicit steps taken, and whether each did anything.
    effects: Vec<(Action, bool)>,
}

/// How often one step type was explored.
#[derive(Clone, Copy, Default)]
pub(crate) struct Covered {
    /// Orderings in which the step did something: those that reached a new
    /// state, and random walks.
    pub(crate) orderings: usize,
    /// Of those, orderings in which at least two more steps followed it.
    pub(crate) early: usize,
    /// Times the step had nothing to do.
    pub(crate) idle: usize,
}

/// How often a long exploration says how far it is.
const PROGRESS: Duration = Duration::from_secs(60);

pub(crate) struct Budget {
    pub(crate) states: usize,
    pub(crate) walks: usize,
    pub(crate) walk_steps: usize,
    pub(crate) seed: u64,
}

pub(crate) struct Summary {
    pub(crate) scenario: &'static str,
    pub(crate) states: usize,
    pub(crate) executions: usize,
    pub(crate) depth: usize,
    pub(crate) walks: usize,
    pub(crate) elapsed: Duration,
    pub(crate) found: Vec<Found>,
    /// Orderings that reached a state seen before.
    pub(crate) merged: usize,
    /// Orderings that no longer reached their earlier state when replayed.
    pub(crate) diverged: usize,
    /// Orderings the budget left unexplored.
    pub(crate) waiting: usize,
    /// Orderings that ended in a failure, so what follows them wasn't seen.
    pub(crate) failed: usize,
    /// Clock steps that went past a nearby deadline.
    pub(crate) stretched: usize,
    /// Coverage by step type.
    pub(crate) steps: BTreeMap<String, Covered>,
}

impl Summary {
    fn cover(&mut self, scenario: &Scenario, effects: &[(Action, bool)], explored: bool) {
        let mut seen = HashSet::new();
        let mut early = HashSet::new();
        for (index, (action, effective)) in effects.iter().enumerate() {
            let label = scenario.label(*action);
            let step = self.steps.entry(label.clone()).or_default();
            if !effective {
                step.idle += 1;
            } else if explored {
                step.orderings += usize::from(seen.insert(label.clone()));
                step.early += usize::from(index + 2 < effects.len() && early.insert(label));
            }
        }
    }

    /// What was really explored: one line for the scenario, one per step type.
    pub(crate) fn coverage(&self) -> String {
        let ended = self.failed + self.diverged;
        let failed = format!("{ended} orderings ended in a failure, and what follows them wasn't explored");
        let rest = match (self.states - ended, self.waiting, ended) {
            (0, _, 0) => "nothing was explored".to_owned(),
            (0, ..) => format!("nothing was explored: {failed}"),
            (_, 0, 0) => "every reachable state seen".to_owned(),
            (_, 0, _) => failed,
            (_, waiting, 0) => format!("{waiting} orderings left when the budget ended"),
            (_, waiting, _) => format!("{waiting} orderings left when the budget ended; {failed}"),
        };
        let mut text = format!(
            "coverage {} on {}: {} orderings reached a new state, {} a known one, {} walks, {} diverged; {rest}",
            self.scenario,
            harness::backend(),
            self.states - ended,
            self.merged,
            self.walks,
            self.diverged,
        );
        if self.stretched > 0 {
            text.push_str(&format!("\n  {} clock steps went past a nearby deadline, so the order before it wasn't explored there", self.stretched));
        }
        for (label, step) in &self.steps {
            text.push_str(&format!(
                "\n  {label}: took effect in {} orderings, {} of them with at least two steps after it; did nothing {} times",
                step.orderings, step.early, step.idle
            ));
        }
        text
    }
}

thread_local! {
    /// Set while this thread runs an execution whose panics are reported
    /// as findings rather than printed.
    static QUIET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn quiet_panics() {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if QUIET.with(std::cell::Cell::get) {
                return;
            }
            default(info);
        }));
    });
}

/// Runs `work` to completion on a thread with room for the explorer's
/// deeply nested (unoptimized) futures, beside a two-worker runtime for
/// the Server's own tasks.
pub(crate) fn block_on<T: Send + 'static, F: std::future::Future<Output = T>>(work: impl FnOnce() -> F + Send + 'static) -> T {
    quiet_panics();
    std::thread::Builder::new()
        .name("explorer".into())
        .stack_size(256 << 20)
        .spawn(move || tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap().block_on(work()))
        .unwrap()
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Awaits one execution, turning a panic (the published-spec checker's, or
/// the explorer's own) into a finding.
async fn guarded<T>(execution: impl std::future::Future<Output = T>) -> Result<T, Failure> {
    use futures_util::FutureExt;
    QUIET.with(|quiet| quiet.set(true));
    let result = std::panic::AssertUnwindSafe(execution).catch_unwind().await;
    QUIET.with(|quiet| quiet.set(false));
    result.map_err(panic_failure)
}

fn panic_failure(payload: Box<dyn std::any::Any + Send>) -> Failure {
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|text| (*text).to_owned()))
        .unwrap_or_else(|| "panic".into());
    if message.contains("unlike the published specs") { fail("published-spec", message) } else { fail("explorer-panic", message) }
}

/// Replays `prefix` without checks up to its last step, checks that step
/// and the state it reaches, then (unless the state was seen) drains.
///
/// `parent` is the state that all steps but the last reached when they were
/// first explored. Reaching another one means a step did something else this
/// time, or nothing, and the search isn't exploring what it reports.
async fn branch(scenario: &'static Scenario, prefix: Vec<Action>, parent: Option<Vec<String>>, seen: Arc<Mutex<HashSet<u64>>>) -> Outcome {
    match guarded(branch_execution(scenario, prefix.clone(), parent, seen)).await {
        Ok((effects, Ok(expanded))) => Outcome { expanded, prefix, failure: None, effects },
        Ok((effects, Err(failure))) => Outcome { expanded: None, prefix, failure: Some(failure), effects },
        Err(error) => Outcome { expanded: None, prefix, failure: Some((error, String::new())), effects: Vec::new() },
    }
}

/// The invariant that a replayed prefix reaches the state it reached before.
pub(crate) const REPLAYED: &str = "explorer-repeat";

type Expanded = Option<(Vec<String>, Vec<Action>)>;

async fn branch_execution(
    scenario: &'static Scenario,
    prefix: Vec<Action>,
    parent: Option<Vec<String>>,
    seen: Arc<Mutex<HashSet<u64>>>,
) -> (Vec<(Action, bool)>, Result<Expanded, (Failure, String)>) {
    let mut world = World::open(scenario, true).await;
    let steps = prefix.len();
    let result = branch_steps(&mut world, prefix, parent, seen).await;
    let diagnosis = world.diagnosis();
    let mut effects = std::mem::take(&mut world.effects);
    // The drain's steps aren't part of the ordering.
    effects.truncate(steps);
    world.close().await;
    (effects, result.map_err(|failure| (failure, diagnosis)))
}

async fn branch_steps(
    world: &mut World,
    prefix: Vec<Action>,
    parent: Option<Vec<String>>,
    seen: Arc<Mutex<HashSet<u64>>>,
) -> Result<Expanded, Failure> {
    world.checking = false;
    if let Some(last) = prefix.last().copied() {
        world.server.specs = false;
        for index in 0..prefix.len() - 1 {
            world.perform(prefix[index]).await?;
        }
        world.server.specs = true;
        world.observe().await?;
        if let Some(parent) = parent
            && !model::skipped(REPLAYED)
            && let Some(difference) = difference(&parent, &world.state())
        {
            return Err(fail(REPLAYED, format!(
                "the explorer's own repeat of these steps, without the last, reached another state than the first time: {difference}")));
        }
        world.checking = true;
        world.perform(last).await?;
    }
    world.checking = true;
    world.observe().await?;
    let (state, fingerprint) = (world.state(), world.fingerprint());
    if !seen.lock().unwrap().insert(fingerprint) {
        return Ok(None);
    }
    let enabled = world.enabled();
    world.drain().await?;
    Ok(Some((state, enabled)))
}

/// The parts of two states that only one of them has.
pub(crate) fn difference(first: &[String], now: &[String]) -> Option<String> {
    let only = |these: &[String], those: &[String]| {
        let mut rest = those.to_vec();
        these.iter().filter(|part| match rest.iter().position(|other| other == *part) {
            Some(at) => { rest.remove(at); false }
            None => true,
        }).cloned().collect::<Vec<_>>().join("; ")
    };
    (first != now).then(|| format!("first [{}], now [{}]", only(first, now), only(now, first)))
}

/// What replaying `prefix` reports when its parent's state was `parent`.
pub(crate) async fn replayed_from(scenario: &'static Scenario, prefix: Vec<Action>, parent: Vec<String>) -> Option<Failure> {
    branch(scenario, prefix, Some(parent), Arc::default()).await.failure.map(|(failure, _)| failure)
}

/// The state that `prefix` reaches, or why it ended.
pub(crate) async fn reached(scenario: &'static Scenario, prefix: Vec<Action>) -> Vec<String> {
    let run = async {
        let mut world = World::open(scenario, true).await;
        world.checking = false;
        let mut result = Ok(());
        for action in prefix {
            if result.is_ok() { result = world.perform(action).await; }
        }
        if result.is_ok() { result = world.observe().await; }
        let state = world.state();
        world.close().await;
        result.map(|()| state)
    };
    match guarded(run).await {
        Ok(Ok(state)) => state,
        Ok(Err(failure)) | Err(failure) => vec![format!("{}: {}", failure.invariant, failure.message)],
    }
}

/// A seeded random walk of at most `steps` explicit steps, checked
/// throughout, then a drain.
async fn walk(scenario: &'static Scenario, seed: u64, steps: usize) -> Outcome {
    match guarded(walk_execution(scenario, seed, steps)).await {
        Ok((prefix, effects, result)) => Outcome { expanded: None, prefix, failure: result.err(), effects },
        Err(error) => Outcome { expanded: None, prefix: Vec::new(), failure: Some((error, String::new())), effects: Vec::new() },
    }
}

async fn walk_execution(
    scenario: &'static Scenario,
    seed: u64,
    steps: usize,
) -> (Vec<Action>, Vec<(Action, bool)>, Result<(), (Failure, String)>) {
    let mut world = World::open(scenario, true).await;
    let result = walk_steps(&mut world, seed, steps).await;
    let prefix = world.trace.clone();
    let effects = world.effects.clone();
    let result = match result {
        Ok(()) => world.drain().await,
        Err(failure) => Err(failure),
    };
    let diagnosis = world.diagnosis();
    if std::env::var_os("DW_EXPLORER_PROFILE").is_some() {
        eprintln!(
            "walk {seed:#018x}: {} steps, {} exchanges, clock +{}s, {:?}",
            prefix.len(),
            world.server.exchanges.len(),
            world.server.advanced_seconds,
            result.as_ref().err().map(|failure| failure.invariant)
        );
    }
    world.close().await;
    (prefix, effects, result.map_err(|failure| (failure, diagnosis)))
}

async fn walk_steps(world: &mut World, seed: u64, steps: usize) -> Result<(), Failure> {
    let mut rng = Rng::new(seed);
    for _ in 0..steps {
        world.observe().await?;
        let enabled = world.enabled();
        if enabled.is_empty() || rng.below(10) == 0 {
            break;
        }
        let action = enabled[rng.below(enabled.len())];
        world.perform(action).await?;
    }
    world.observe().await
}

/// Performs `actions` in order, skipping any that is not enabled when its
/// turn comes, checking every step, then drains. Returns the steps taken.
pub(crate) async fn replay(
    scenario: &'static Scenario,
    actions: Vec<Action>,
    verbose: bool,
) -> (Vec<Action>, Result<(), (Failure, String)>) {
    match guarded(replay_execution(scenario, actions, verbose)).await {
        Ok(result) => result,
        Err(error) => (Vec::new(), Err((error, String::new()))),
    }
}

async fn replay_execution(
    scenario: &'static Scenario,
    actions: Vec<Action>,
    verbose: bool,
) -> (Vec<Action>, Result<(), (Failure, String)>) {
    let mut world = World::open(scenario, true).await;
    let mut taken = Vec::new();
    let result = replay_steps(&mut world, actions, &mut taken).await;
    if verbose {
        for exchange in &world.server.exchanges {
            eprintln!("  {}", exchange.line);
        }
    }
    let diagnosis = world.diagnosis();
    world.close().await;
    (taken, result.map_err(|failure| (failure, diagnosis)))
}

async fn replay_steps(world: &mut World, actions: Vec<Action>, taken: &mut Vec<Action>) -> Result<(), Failure> {
    for action in actions {
        world.observe().await?;
        if !world.enabled().contains(&action) {
            continue;
        }
        taken.push(action);
        world.perform(action).await?;
    }
    world.observe().await?;
    world.drain().await
}

/// Removes steps while the same invariant still breaks.
async fn shrink(scenario: &'static Scenario, invariant: &'static str, mut actions: Vec<Action>) -> (Vec<Action>, String, String) {
    let mut message = String::new();
    let mut diagnosis = String::new();
    let (taken, result) = replay(scenario, actions.clone(), false).await;
    match result {
        Err((failure, seen)) if failure.invariant == invariant => {
            actions = taken;
            message = failure.message;
            diagnosis = seen;
        }
        // Does not reproduce as a checked replay: keep it as found.
        _ => return (actions, message, diagnosis),
    }
    let mut budget = 80;
    let mut chunk = (actions.len() / 2).max(1);
    while chunk >= 1 && budget > 0 {
        let mut removed = false;
        let mut start = 0;
        while start < actions.len() && budget > 0 {
            let end = (start + chunk).min(actions.len());
            let mut candidate = actions[..start].to_vec();
            candidate.extend_from_slice(&actions[end..]);
            budget -= 1;
            let (taken, result) = replay(scenario, candidate, false).await;
            match result {
                Err((failure, seen)) if failure.invariant == invariant => {
                    actions = taken;
                    message = failure.message;
                    diagnosis = seen;
                    removed = true;
                }
                _ => start += chunk,
            }
        }
        if !removed {
            if chunk == 1 {
                break;
            }
            chunk /= 2;
        }
    }
    (actions, message, diagnosis)
}

async fn found(scenario: &'static Scenario, prefix: Vec<Action>, failure: Failure, diagnosis: String, how: String) -> Found {
    let (shrunk, message, shrunk_diagnosis) = shrink(scenario, failure.invariant, prefix.clone()).await;
    Found {
        scenario: scenario.name,
        invariant: failure.invariant,
        message: if message.is_empty() { failure.message } else { message },
        original: prefix,
        shrunk,
        how,
        diagnosis: if shrunk_diagnosis.is_empty() { diagnosis } else { shrunk_diagnosis },
    }
}

/// Explores one scenario: breadth-first over distinct states, then random walks.
pub(crate) async fn explore(scenario: &'static Scenario, budget: Budget) -> Summary {
    let started = Instant::now();
    let stretched = super::model::STRETCHED.load(std::sync::atomic::Ordering::Relaxed);
    let seen = Arc::new(Mutex::new(HashSet::new()));
    // Each ordering, with the state its parent reached.
    let mut queue: VecDeque<(Vec<Action>, Option<Vec<String>>)> = VecDeque::from([(Vec::new(), None)]);
    if !scenario.opening.is_empty() {
        let step = |label: &str| scenario.parse(label).unwrap_or_else(|| panic!("{}: no step {label}", scenario.name));
        queue.push_front((scenario.opening.split(',').map(step).collect(), None));
    }
    let mut summary = Summary {
        scenario: scenario.name,
        states: 0,
        executions: 0,
        depth: 0,
        walks: 0,
        elapsed: Duration::ZERO,
        found: Vec::new(),
        merged: 0,
        diverged: 0,
        waiting: 0,
        failed: 0,
        stretched: 0,
        steps: BTreeMap::new(),
    };
    let mut told = Instant::now();
    let mut progress = |summary: &Summary, waiting: usize| {
        if told.elapsed() >= PROGRESS {
            told = Instant::now();
            eprintln!(
                "progress {} on {}: {} of at most {} states, depth {}, {waiting} orderings waiting, {} of {} walks, {} executions, {:.0}s",
                summary.scenario,
                harness::backend(),
                summary.states,
                budget.states,
                summary.depth,
                summary.walks,
                budget.walks,
                summary.executions,
                started.elapsed().as_secs_f64()
            );
        }
    };
    let mut invariants: HashSet<&'static str> = HashSet::new();
    while summary.states < budget.states {
        let Some((prefix, parent)) = queue.pop_front() else { break };
        progress(&summary, queue.len());
        summary.executions += 1;
        let outcome = branch(scenario, prefix, parent, seen.clone()).await;
        summary.cover(scenario, &outcome.effects, outcome.expanded.is_some());
        if let Some((failure, diagnosis)) = outcome.failure {
            summary.diverged += usize::from(failure.invariant == REPLAYED);
            if failure.invariant == REPLAYED {
                eprintln!("diverged {}: {}", scenario.trace(&outcome.prefix), failure.message);
            }
            summary.failed += usize::from(failure.invariant != REPLAYED);
            if invariants.insert(failure.invariant) {
                let how = format!("breadth-first search, depth {} (state {})", outcome.prefix.len(), summary.states + 1);
                summary.found.push(found(scenario, outcome.prefix, failure, diagnosis, how).await);
            }
            summary.states += 1;
            continue;
        }
        let Some((state, enabled)) = outcome.expanded else {
            summary.merged += 1;
            continue;
        };
        summary.states += 1;
        summary.depth = summary.depth.max(outcome.prefix.len());
        for action in enabled {
            let mut next = outcome.prefix.clone();
            next.push(action);
            queue.push_back((next, Some(state.clone())));
        }
    }
    summary.waiting = queue.len();
    let mut seeds = Rng::new(budget.seed ^ fnv(scenario.name));
    for _ in 0..budget.walks {
        let seed = seeds.next_u64();
        progress(&summary, 0);
        summary.walks += 1;
        summary.executions += 1;
        let outcome = walk(scenario, seed, budget.walk_steps).await;
        summary.cover(scenario, &outcome.effects, true);
        if let Some((failure, diagnosis)) = outcome.failure
            && invariants.insert(failure.invariant)
        {
            let how = format!("random walk, seed {seed:#018x}, {} steps", outcome.prefix.len());
            summary.found.push(found(scenario, outcome.prefix, failure, diagnosis, how).await);
        }
    }
    summary.elapsed = started.elapsed();
    summary.stretched = super::model::STRETCHED.load(std::sync::atomic::Ordering::Relaxed) - stretched;
    summary
}

fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ byte as u64).wrapping_mul(0x0100_0000_01b3))
}

pub(crate) fn report(found: &Found) -> String {
    let scenario = scenarios::SCENARIOS.iter().find(|s| s.name == found.scenario).unwrap();
    let trace = scenario.trace(&found.shrunk);
    format!(
        "{} ({}) [{}] on {}, found by {}\n  {}\n  shrunk: {} step(s) then drain: {}\n  first found as: {}\n  replay: DW_EXPLORER_REPLAY='{}:{}' cargo test --test interleavings replay -- --nocapture\n{}",
        found.scenario,
        scenario.summary,
        found.invariant,
        harness::backend(),
        found.how,
        found.message,
        found.shrunk.len(),
        if trace.is_empty() { "(nothing)".into() } else { trace.clone() },
        scenario.trace(&found.original),
        found.scenario,
        trace,
        found.diagnosis
    )
}
