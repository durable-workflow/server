use std::{
    collections::BTreeMap,
    fmt::Write,
    sync::{LazyLock, Mutex, atomic::{AtomicU64, Ordering::Relaxed}},
    time::{Duration, Instant},
};

tokio::task_local! { pub(super) static REQUEST_ROUTE: String; }

static ROUTES: LazyLock<Mutex<BTreeMap<String, (u64, u64)>>> = LazyLock::new(Mutex::default);

pub(super) static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("DW_LOCAL_TRANSITION_PROFILE").as_deref() == Ok("1"));

static QUEUE_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);
static QUEUE_SAMPLES: LazyLock<Mutex<Vec<QueueSample>>> = LazyLock::new(Mutex::default);

struct QueueSample {
    kind: &'static str,
    enqueued: u64,
    acquired: u64,
}

pub(super) fn enqueue_sample() -> Option<u64> {
    ENABLED.then(|| QUEUE_EPOCH.elapsed().as_micros() as u64)
}

pub(super) fn record_queue_sample(enqueued: Option<u64>) {
    let Some(enqueued) = enqueued else { return; };
    let acquired = QUEUE_EPOCH.elapsed().as_micros() as u64;
    let kind = REQUEST_ROUTE.try_with(|route| match route.as_str() {
        "POST /api/worker/activity-tasks/{task_id}/continuation/complete" => "continuation",
        "POST /api/worker/workflow-tasks/{task_id}/complete" => "workflow_complete",
        _ => "other",
    }).unwrap_or("other");
    let mut samples = QUEUE_SAMPLES.lock().unwrap_or_else(|error| error.into_inner());
    if samples.len() < 8_192 {
        samples.push(QueueSample { kind, enqueued, acquired });
    }
}

const BOUNDS: [u64; 15] =
    [125, 250, 500, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 64_000, 128_000, 256_000, 512_000, 1_024_000, 2_048_000];

pub(super) enum Phase {
    Queue,
    Lock,
    HoldBeforeCommit,
    Commit,
    WaitRank,
    RunSummary,
    SummaryHistory,
}

const LABELS: [&str; 7] = ["queue", "lock_query", "hold_before_commit", "commit", "wait_rank", "run_summary", "summary_history"];

struct Histogram {
    sum_micros: AtomicU64,
    bins: [AtomicU64; BOUNDS.len() + 1],
}

static HISTOGRAMS: [Histogram; LABELS.len()] = [const {
    Histogram { sum_micros: AtomicU64::new(0), bins: [const { AtomicU64::new(0) }; BOUNDS.len() + 1] }
}; LABELS.len()];

pub(super) fn observe(phase: Phase, elapsed: Duration) {
    if !*ENABLED {
        return;
    }
    let micros = elapsed.as_micros() as u64;
    if matches!(phase, Phase::Queue) {
        let request = REQUEST_ROUTE.try_with(Clone::clone).unwrap_or_else(|_| "background".into());
        let mut routes = ROUTES.lock().unwrap_or_else(|error| error.into_inner());
        let total = routes.entry(request).or_default();
        total.0 += 1;
        total.1 += micros;
    }
    let histogram = &HISTOGRAMS[phase as usize];
    let position = BOUNDS.partition_point(|&bound| bound < micros);
    histogram.sum_micros.fetch_add(micros, Relaxed);
    histogram.bins[position].fetch_add(1, Relaxed);
}

pub(super) fn append(output: &mut String) {
    if !*ENABLED {
        return;
    }
    for (route, &(count, micros)) in ROUTES.lock().unwrap_or_else(|error| error.into_inner()).iter() {
        let _ = writeln!(output, "dw_local_transition_micros_route_count{{route=\"{route}\"}} {count}");
        let _ = writeln!(output, "dw_local_transition_micros_route_sum{{route=\"{route}\"}} {micros}");
    }
    let samples = QUEUE_SAMPLES.lock().unwrap_or_else(|error| error.into_inner());
    for (index, sample) in samples.iter().enumerate() {
        let _ = writeln!(output, "dw_local_transition_micros_queue_trace{{ordinal=\"{index}\",kind=\"{}\",enqueued_us=\"{}\"}} {}", sample.kind, sample.enqueued, sample.acquired);
    }
    drop(samples);
    for (phase, histogram) in LABELS.iter().zip(&HISTOGRAMS) {
        let mut count = 0;
        for (position, bin) in histogram.bins.iter().enumerate() {
            count += bin.load(Relaxed);
            let label = BOUNDS.get(position).map(u64::to_string).unwrap_or_else(|| "+Inf".into());
            let _ = writeln!(
                output, "dw_local_transition_micros_bucket{{phase=\"{phase}\",le=\"{label}\"}} {count}",
            );
        }
        let sum = histogram.sum_micros.load(Relaxed);
        let _ = writeln!(output, "dw_local_transition_micros_count{{phase=\"{phase}\"}} {count}");
        let _ = writeln!(output, "dw_local_transition_micros_sum{{phase=\"{phase}\"}} {sum}");
    }
}
