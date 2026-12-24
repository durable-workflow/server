# Temporal comparison race

This harness races the native Server against Temporal's server on the kind of
small VPS that users buy (Server #1081). It runs the same workflow and
activity code on both sides and reports the slowest native backend against
Temporal.

Stage 1 reports the comparison and retains its evidence. Calibration of the
noise band, regression bisects, the release gate and the public page come
later. Results become publishable after calibration sets the noise band.

## What a run does

- **Races.** `five-steps` runs 200 workflows of five sequential activities,
  each of which sleeps 20 ms. `five-local-steps` runs the same workflow with
  local activities. Workflow and activity type names are the same on both
  sides (`race.five_steps` and `race.step`, `race.five_local_steps` and `race.local_step`).
- **Long-history race (Native source comparisons only).** `long-steps`
  (`race.long_steps`) runs 100 sequential `race.step` activities per
  workflow, so each run's history grows to several hundred events. It measures
  costs that grow with history length, such as the commit-time run-summary
  projection (Server #1683). Only a Native source A/B/B/A comparison
  (`baseline_server_ref`) runs it, with a fixed workload: 20 workflows per rep
  after a 2-workflow warmup, and a 900-second rep timeout. Temporal's
  RoadRunner worker has no such workflow, so the Temporal comparison and the
  other paired experiments refuse it.
- **Order.** For each race, one system at a time on the target: Temporal,
  native SQLite, native MySQL 8.0, native PostgreSQL 16, then Temporal again.
  Each system gets a fresh Compose project and fresh database volumes. Each
  system runs a 20-workflow warmup and then 5 reps.
- **Workers.** Six Durable Workflow PHP SDK workers, or six RoadRunner
  workers running the Temporal PHP SDK, on the driver. One RoadRunner worker
  runs one workflow PHP process and one activity PHP process, RoadRunner's
  minimum. The RoadRunner image has the protobuf extension that Temporal
  recommends for PHP workers.
- **Timing.** The load generator runs on the driver and takes every time on
  the driver's clock. Race time runs from the first start request to the last
  observed close. Workflow time runs from a workflow's start request to its
  observed close. Both sides start workflows through the same pool of 16
  concurrent starts. Each side then observes each workflow's close through
  its own long poll, with nothing polled on a timer. Temporal closes come
  from the client's close-event history long poll. Native closes come from
  the run's history long poll (`GET /api/workflows/{id}/runs/{run}/history`
  with `wait_new_event=1`), followed from sequence to sequence until the
  run's terminal event. The native Server answers that poll only after the
  history commit, so it can only delay a native close.

  Before Server #1683, the load generator listed running race workflows every
  50 ms. That list was a large share of the native target database's
  statement CPU, so native was measured with load that Temporal's side did
  not carry. Runs from before the change say so in their summary.
- **Headline.** For each race, the ratio of the slowest native backend's
  median race time to Temporal's (the mean of its two runs). All three
  backends are always reported, and SQLite is never the headline on its own.
  If the two Temporal runs differ by more than the drift threshold
  (provisionally 10% until calibration), the run is marked unusable.

## Fairness rules the harness enforces

`scripts/perf/temporal_compare.py` refuses to run when one of these fails:

- Every image is pinned by digest in [images.lock.json](images.lock.json):
  Temporal, RoadRunner, PHP, Composer, MySQL 8.0, PostgreSQL 16, the Rust
  builder and runtime of `Dockerfile.native`, and the uv image. Every harness
  Dockerfile base and every Compose service image must be listed there or be
  an image the harness just built. A digest bump is a reviewed pull request.
- Both SDKs install from lock files: `workers/sdk-php/composer.lock` and
  `workers/roadrunner/composer.lock`. The load generator installs
  `scripts/perf/uv.lock`.
- Default durability. Commands, entrypoints and environments may not relax
  commit durability (`synchronous=OFF`, `innodb_flush_log_at_trx_commit=2`,
  `sync_binlog=0`, `fsync=off`, `synchronous_commit=off`, any
  `--sqlite-pragma`, in-memory or tmpfs databases). At runtime the harness
  reads MySQL's and PostgreSQL's settings back. MySQL refuses connections
  without TLS, and the native Server connects with `DB_SSLMODE=require`.
  Temporal runs `start-dev` on a SQLite file with SQLite's defaults, and the
  native Server uses its own (WAL, `synchronous=FULL`).
- Services talk over TCP. Databases sit behind the target's Compose network,
  and the driver reaches the target over the private network.
- Every system starts on fresh volumes. The harness refuses a project that
  already has volumes and checks that teardown removed them.
- The harness prepares the images before the first idle check. Before each
  system it samples both hosts in parallel over five seconds. A slot starts
  only when both use at most 10% CPU and neither is running other
  containers. Busy hosts are sampled again for up to 75 seconds per slot,
  inside the controller's existing run deadline. A slot that stays busy is
  refused. Every sample and attempt is retained in `summary.json`. The Vultr
  workflow also records up to five guest process names with the most CPU ticks
  in each window. The read-only sampler uses Linux process names and CPU
  counters when the same process is present at both ends of the window.
  Local stand-in runs leave guest process sampling off by default.

## Outputs

`summary.json` records the configuration, every rep, each system's median,
spread, p50 and p95 workflow time, the Temporal drift, and provenance: the
harness and native Server commits, the GitHub run, every image digest and
built image ID, the SDK versions, Temporal's and RoadRunner's versions, the
plan and region, and both hosts' CPU model, memory, OS, kernel and Docker
version, plus every idle check. `summary.md` is the job summary table. Rep
files and container logs sit next to them.

The Durable Workflow PHP SDK changed from 3.50.0 to 3.70.0 with the run of
27 December 2026. A jump between that run and the ones before it isn't the
Server's alone.

Target CPU during each rep (#1683): from the time the workers start until
teardown, a small read-only container on the target writes one line a second.
Each line holds the host's `/proc/stat` CPU counters, the run queue and every
container's cgroup CPU time. The race and its database share the target, so
this one sampler covers both. Each rep keeps only the intervals wholly inside
its race window, in `target_cpu`. Each system's `summary.target_cpu` gives the
median, p95 and time-weighted mean of the user, system, idle, iowait and
steal fractions, the run queue, and each container's share of the target
CPU, including the sampler's own share. The raw lines are in
`cpu/<race>-<slot>-<system>-target.log`. `summary.md` has a row per cell, and
compares the Native MySQL five-step idle median with the 30% that
per-instance locking needs (`docs/design/writer-lock-narrowing.md`).

For each Native MySQL slot, the harness also resets MySQL's statement
summaries after the warmup. After the last rep it records `mysql_statements`:

- **Text-protocol statements**, from
  `performance_schema.events_statements_summary_by_digest`: the top
  statements by total latency, with calls, lock time, CPU time and rows
  examined. Native sends only transaction control this way: `COMMIT`,
  `BEGIN`, savepoints and `SET TRANSACTION`.
- **Prepared statements** (`prepared`): every read and write Native runs is a
  server-side prepared statement. MySQL records their executions as
  `statement/com/Execute` without a digest, so they are not in the digest
  table. The harness sums `performance_schema.prepared_statements_instances`
  by statement text across connections and keeps the top 15 by total time
  and the top 15 by CPU time, each with calls, CPU, lock time, rows
  examined, affected and sent, and executions without an index. It also
  keeps the totals, the share of `statement/com/Execute` they cover, the
  statement totals per command, and the checkpoint triggers'
  executions from `events_statements_summary_by_program`.
- The deltas of InnoDB row-lock waits and fsync counters.

The reset turns on MySQL's `events_statements_cpu` consumer, which is off by
default, so statement CPU time is recorded. It changes no schema and no
durability setting. If any of these diagnostics is unavailable, the rep is
still kept.

## Run it on Vultr

The `Temporal Compare` workflow
([temporal-compare.yml](../../.github/workflows/temporal-compare.yml)) accepts
manual dispatch from `main`. For a bounded trial, set the repository variable
`DW_TEMPORAL_COMPARE_ENABLED` to its exclusive UTC end date (`YYYY-MM-DD`).
New scheduled comparisons stop at midnight UTC on that date. For ongoing
scheduling, set the variable to `true`. The schedule is weekly: at 22:43 UTC
on Sundays, the workflow runs both plans serially and uploads a separate
`temporal-compare-<plan>` artifact for each. The Monday–Saturday nightly ended
on 2026-12-15 (#1081). Vultr hands the same plan different CPU generations
from night to night, which moved absolute times by up to 3.4× while the
Native-to-Temporal ratios stayed put, so a weekly ratio is enough. Use manual
dispatch for experiments. Compare ratios, not absolute seconds, across runs,
and check the host CPU in each summary's Hosts table. The race job runs in
the `perf-soak` environment with `VULTR_PERF_API_KEY`.

`scripts/perf/run-vultr-temporal-compare.sh` creates a
VPC, a target VM (`vhp-2c-4gb-amd` by default, or `vhp-1c-2gb-amd`) and a
`vhp-4c-8gb-amd` driver. The target's firewall admits SSH only from the
runner and the driver. The race port is published only on the target's
private address, in a VPC that holds only the two VMs. Docker's published
ports bypass the host firewall, so the bind address is what limits them. The
driver builds the native Server from the requested commit and the worker
images, then runs the race. The controller's
exit trap deletes both VMs and the VPC and verifies they are gone, by a 404
for each and by listing instances under the run's unique label. A failed
check fails the job.

The controller refuses to start when the worst-case cost could exceed
`max_spend_usd`. The worst case is the VM lifetime cap (180 minutes, billed
as 3 started hours) at the plans' published hourly prices. The deadlines are
fixed before any VM exists. Every SSH and scp call runs under `timeout`, so
remote work stops 18 minutes before the cap. That leaves 3 minutes to copy
the results and 15 minutes to delete and verify both VMs. The cap is also
pulled in so deletion ends at least 10 minutes before the job's
`timeout-minutes`, and the trap still runs. A failed instance or VPC listing
fails the check: an unreadable listing never counts as empty. If a runner
dies before its trap runs, the next run deletes race VMs older than the cap.
The workflow's `cleanup_only` input, or
`scripts/perf/run-vultr-temporal-compare.sh cleanup`, does the same on
demand.

`DW_RACE_DRY_RUN=1 scripts/perf/run-vultr-temporal-compare.sh` prints the
cost computation and every Vultr call it would make, including the deletes
and checks, without making any. Set `GITHUB_RUN_ID`, `GITHUB_RUN_ATTEMPT` and
`GITHUB_SHA` first.

## Run it locally

A local run is a functional check, never a measurement. With Docker Compose
on one host, the target and driver are separate Compose projects:

```bash
python3 scripts/perf/temporal_compare.py run --output build/race-local \
  --workflows 20 --reps 1 --warmup-workflows 5 \
  --local-stand-in --allow-busy-hosts \
  --target-bind 172.17.0.1 --target-address 172.17.0.1 \
  --temporal-port 17233 --native-port 18080 --native-source .
```

`--local-stand-in` applies the container limits in
`local-target.compose.yml` and `local-driver.compose.yml`. Such a run, or one
with the idle check off, is never marked publishable.
`python3 scripts/perf/temporal_compare.py check` verifies the pins without
starting anything.

Tests: `uv run --project scripts/perf python -m unittest tests/Unit/Support/temporal_compare_test.py`.
