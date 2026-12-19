# Deterministic simulation testing (DST)

Because the Rust Server serializes write transitions behind a single
database-wide transition lock ([rust-server-transition-locking.md](rust-server-transition-locking.md)),
timing, crash-restart, lease-expiry, and long-poll liveness properties can be
explored deterministically in-process without paid cloud runners (Server #1960).

## Architecture

- **Debug-only simulation hooks (`src/runtime/simulation.rs`):** compiled only
  under `#[cfg(debug_assertions)]`, providing:
  - an atomic simulated clock offset applied to `store::now()` (covering lease
    expiry, pending timer firing, worker heartbeat staleness, and repair sweeps
    without wall-clock sleeps);
  - a transition-lock fault injector on `Store::queue_transition_until` that
    deterministically returns `RuntimeError::TransitionQueueTimeout` to test
    transient write-path unavailability and retry safety;
  - `Runtime::simulation_maintenance_tick()` to run `fire_due_timers()`,
    `fire_due_schedules()`, and an unthrottled repair pass synchronously after
    simulated clock jumps.
- **Seeded simulation harness (`tests/deterministic_simulation.rs`):** runs as
  an isolated integration test binary over a file-backed SQLite database so
  crash-restarts (`runtime.close().await` followed by reopening a fresh
  `Runtime` on the same database file) exercise real durable recovery.

## Faults & interleavings exercised

- **Crash-restart:** closes and reopens the `Runtime` mid-flight on the same
  file-backed SQLite database multiple times per seed.
- **Clock advancement / skew:** advances `store::now()` in bounded jumps to
  trigger lease expiry, pending timer firing, and cleanup deadlines.
- **Transition-lock fault injection:** injects transient
  `TransitionQueueTimeout` failures at the write-lock boundary and verifies zero
  partial writes or state corruption.
- **Network / worker faults:** dropped responses with idempotent
  `poll_request_id` replay, abandoned leases, forged lease-token attempts,
  worker registration token rotations, and concurrent cancellation.
- **Background sweeps:** interleaves `simulation_maintenance_tick()` and
  `POST /api/system/repair/pass`.
- **Long-poll deadlines & cancellation:** tests empty-queue long-poll timeout
  bounds, wake-on-arrival latency, and mid-poll future cancellation (simulated
  abrupt client disconnect) followed by sweep recovery.

## Invariants asserted

- **Safety:**
  - zero double-active workflow task leases or activity attempts;
  - zero leased tasks with an empty `lease_owner`;
  - strictly contiguous, monotonically non-shrinking history (`1..=N`) with at
    most one terminal event strictly last;
  - terminal runs stay immutable (status and history length never change).
- **Liveness / progress:**
  - after chaos stops and faults are disarmed, every started workflow converges
    to a terminal state within a bounded drain budget (zero runs stuck `waiting`
    with nothing to wake them);
  - zero open (`ready`/`leased`) tasks or `pending` timers remain once all runs
    are closed;
  - non-cancelled long-polls return within their deadline and cancelled
    long-polls never permanently wedge a task.

## Running locally and reproducing failures

Run the default CI seed sweep:

```bash
cargo test --test deterministic_simulation -- --nocapture
```

Run a deeper local sweep (e.g., 32 seeds):

```bash
DW_DST_SEEDS=32 cargo test --test deterministic_simulation -- --nocapture
```

Any invariant failure prints the exact failing seed, transition/restart/fault
counters, the last 40 schedule steps, and a copy-pasteable reproduction command:

```bash
DW_DST_SEED=0xd5701960cafe0001 cargo test --test deterministic_simulation -- --nocapture
```

## CI

`tests/deterministic_simulation.rs` runs automatically as part of
`cargo test --locked --offline --all-targets` in
`.github/workflows/shared-server-fixtures.yml`.
