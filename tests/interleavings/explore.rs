//! Breadth-first exploration with state hashing, seeded random walks,
//! shrinking and replay.

use super::*;
use model::{Action, Failure, Scenario, World, fail};
use std::collections::{HashSet, VecDeque};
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
    expanded: Option<(u64, Vec<Action>)>,
    prefix: Vec<Action>,
    failure: Option<(Failure, String)>,
}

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
async fn branch(scenario: &'static Scenario, prefix: Vec<Action>, seen: Arc<Mutex<HashSet<u64>>>) -> Outcome {
    match guarded(branch_execution(scenario, prefix.clone(), seen)).await {
        Ok(Ok(expanded)) => Outcome { expanded, prefix, failure: None },
        Ok(Err(failure)) => Outcome { expanded: None, prefix, failure: Some(failure) },
        Err(error) => Outcome { expanded: None, prefix, failure: Some((error, String::new())) },
    }
}

type Expanded = Option<(u64, Vec<Action>)>;

async fn branch_execution(
    scenario: &'static Scenario,
    prefix: Vec<Action>,
    seen: Arc<Mutex<HashSet<u64>>>,
) -> Result<Expanded, (Failure, String)> {
    let mut world = World::open(scenario, true).await;
    let result = branch_steps(&mut world, prefix, seen).await;
    let diagnosis = world.diagnosis();
    world.close().await;
    result.map_err(|failure| (failure, diagnosis))
}

async fn branch_steps(world: &mut World, prefix: Vec<Action>, seen: Arc<Mutex<HashSet<u64>>>) -> Result<Expanded, Failure> {
    world.checking = false;
    if let Some(last) = prefix.last().copied() {
        world.server.specs = false;
        for index in 0..prefix.len() - 1 {
            world.perform(prefix[index]).await?;
        }
        world.server.specs = true;
        world.observe().await?;
        world.checking = true;
        world.perform(last).await?;
    }
    world.checking = true;
    world.observe().await?;
    let fingerprint = world.fingerprint();
    if !seen.lock().unwrap().insert(fingerprint) {
        return Ok(None);
    }
    let enabled = world.enabled();
    world.drain().await?;
    Ok(Some((fingerprint, enabled)))
}

/// A seeded random walk of at most `steps` explicit steps, checked
/// throughout, then a drain.
async fn walk(scenario: &'static Scenario, seed: u64, steps: usize) -> Outcome {
    match guarded(walk_execution(scenario, seed, steps)).await {
        Ok((prefix, result)) => Outcome { expanded: None, prefix, failure: result.err() },
        Err(error) => Outcome { expanded: None, prefix: Vec::new(), failure: Some((error, String::new())) },
    }
}

async fn walk_execution(scenario: &'static Scenario, seed: u64, steps: usize) -> (Vec<Action>, Result<(), (Failure, String)>) {
    let mut world = World::open(scenario, true).await;
    let result = walk_steps(&mut world, seed, steps).await;
    let prefix = world.trace.clone();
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
    (prefix, result.map_err(|failure| (failure, diagnosis)))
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
    let seen = Arc::new(Mutex::new(HashSet::new()));
    let mut queue: VecDeque<Vec<Action>> = VecDeque::from([Vec::new()]);
    let mut summary =
        Summary { scenario: scenario.name, states: 0, executions: 0, depth: 0, walks: 0, elapsed: Duration::ZERO, found: Vec::new() };
    let mut invariants: HashSet<&'static str> = HashSet::new();
    while summary.states < budget.states {
        let Some(prefix) = queue.pop_front() else { break };
        summary.executions += 1;
        let outcome = branch(scenario, prefix, seen.clone()).await;
        if let Some((failure, diagnosis)) = outcome.failure {
            if invariants.insert(failure.invariant) {
                let how = format!("breadth-first search, depth {} (state {})", outcome.prefix.len(), summary.states + 1);
                summary.found.push(found(scenario, outcome.prefix, failure, diagnosis, how).await);
            }
            summary.states += 1;
            continue;
        }
        let Some((_, enabled)) = outcome.expanded else { continue };
        summary.states += 1;
        summary.depth = summary.depth.max(outcome.prefix.len());
        for action in enabled {
            let mut next = outcome.prefix.clone();
            next.push(action);
            queue.push_back(next);
        }
    }
    let mut seeds = Rng::new(budget.seed ^ fnv(scenario.name));
    for _ in 0..budget.walks {
        let seed = seeds.next_u64();
        summary.walks += 1;
        summary.executions += 1;
        let outcome = walk(scenario, seed, budget.walk_steps).await;
        if let Some((failure, diagnosis)) = outcome.failure
            && invariants.insert(failure.invariant)
        {
            let how = format!("random walk, seed {seed:#018x}, {} steps", outcome.prefix.len());
            summary.found.push(found(scenario, outcome.prefix, failure, diagnosis, how).await);
        }
    }
    summary.elapsed = started.elapsed();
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
