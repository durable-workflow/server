# Server Perf Runner

Three harnesses exercise the Native Server's runtime behavior. None is a capacity
claim: the capacity suite in [`benchmarks/capacity`](../benchmarks/capacity/v2)
defines the measurement protocol for published capacity numbers.

## Native bounded-growth smoke

The `smoke` job of the [Server Perf](../.github/workflows/server-perf.yml)
workflow runs on GitHub-hosted runners for pull requests and pushes that touch
the perf harnesses, and on manual dispatch. It starts the published Native
stack from [`docker-compose.published.yml`](../docker-compose.published.yml)
(Native and MySQL). It uses the image that file defaults to, or the dispatched
`server_image`. `scripts/perf/run-native-perf-smoke.sh` then runs
`scripts/perf/native_perf_smoke.py` against it:

- it creates 4 namespaces and registers one worker for each of 8 task queues;
  each worker long-polls workflow tasks, completes every task it leases, and
  heartbeats with its registration token;
- a pool of 8 starts 1,000 workflows across the queues;
- a sampler reads `/api/health` latency and the server container's memory
  (`docker stats`) once a second;
- after the workload, idle workers keep polling for a short drain, and the
  server's memory is sampled once more.

The run fails if any workflow start fails, if fewer than 98% of the workflows
complete within the deadline, if a health probe fails or takes longer than
3 seconds, or if the server's memory exceeds 128 MiB at its peak or after the
drain. It writes `build/perf/summary.json` and `summary.md`; the job adds
the summary to the Action summary and uploads `build/perf/` as
`server-perf-smoke`.

The smoke measures the published release, not the pull request's source.
`tests/Unit/Support/native_perf_smoke_test.py` covers its result gates.

## Temporal comparison race

The [Temporal Compare](../.github/workflows/temporal-compare.yml) workflow races
the Native Server on SQLite, MySQL and PostgreSQL against Temporal's server on
a disposable Vultr target and driver pair. It can also compare two Native
source revisions. The harness, its fairness rules and the GitHub configuration
it needs (the `perf-soak` environment and `VULTR_PERF_API_KEY`) are described
in [`benchmarks/temporal-compare/README.md`](../benchmarks/temporal-compare/README.md).

## Multi-shape soak and chaos harness

`scripts/perf/soak_chaos.py` drives six concurrent workflow shapes over the
plain HTTP worker protocol (`fanout`, `timer-signal`, `continue-chain`,
`child-tree`, `cancel-abandon`, and `update-race`) against one or more live
Native Server replicas (`--base-urls`) while injecting:

- periodic worker registration-token rotation (`--chaos-worker-churn`),
- duplicate completion retries and conflicting keyed-signal / keyed-update
  probes (`--chaos-duplicate-rate`),
- rolling hard `SIGKILL` container restarts (`--chaos-restart-containers`,
  `--chaos-restart-interval`) with automatic failover across live replicas and
  optional peak memory bounds (`--max-server-memory-mb`).

After draining, it audits every launched run (including continuation chains and
child runs) for 100% terminal liveness, strictly contiguous `1..=N` history
sequences, at-most-once settlement per `activity_attempt_id`, zero duplicate
`UpdateAccepted` / `UpdateApplied` records, single-winner keyed-signal and
keyed-update receipts, post-cancellation survival of abandoned activities
alongside ordinary-activity fencing, and final `/api/health` + `/api/ready`
readiness on every replica.

The [Multi-Replica Chaos Soak](../.github/workflows/soak-chaos.yml) workflow
runs `scripts/perf/run-vultr-soak-chaos.sh` and
`scripts/perf/vultr_soak_remote.py` on a disposable Vultr VM (using the same
`perf-soak` environment, `VULTR_PERF_API_KEY`, hard spend cap, and verified
deletion traps as Temporal Compare), exercising two Native Server replicas
against pinned PostgreSQL and MySQL containers from
`benchmarks/temporal-compare/images.lock.json`.
`tests/Unit/Support/soak_chaos_test.py` covers its Avro codec, history auditor,
multi-replica failover, memory parser, container reference validation, and
Vultr controller dry-run guards in the `contract` job of
[Server Perf](../.github/workflows/server-perf.yml).
