# High Availability and Failover Validation

This note records the operator-side contract for self-serve high-availability
deployments of the native Durable Workflow Server. It covers the failure
modes the Server survives **inside one region**: managed-database failover
(MySQL/Aurora writer promotion, RDS Multi-AZ failover, PostgreSQL Patroni
promotion, Cloud SQL failover, etc.), API-node loss, worker loss, and a
restart of every API node.

It is the server-side view of the engine contract in
[`durable-workflow/workflow#docs/deployment/ha-failover.md`](https://github.com/durable-workflow/workflow/blob/main/docs/deployment/ha-failover.md).
The library contract names what the engine guarantees during each event
class; this document names the operator topology, validation harness, and
recovery-packet evidence required to claim the self-serve HA contract on the
published native image and Compose recipes.

Cross-region active/passive recovery is a different contract and lives in
[`docs/multi-region-validation.md`](multi-region-validation.md). HA inside
one region (the subject of this document) and active/passive across regions
are layered: the multi-region contract assumes the single-region HA
contract holds inside the active region.

## Decision

Proceed with a narrow, self-serve single-region HA contract.

The HA shape extends the [small-cluster contract](small-cluster-validation.md)
with explicit behavior under managed-database failover, API-node loss, worker
loss, and a restart of every API node. The contract is bounded to the topology
the [exact-artifact rehearsal](#exact-artifact-rehearsal) validates; it does
not introduce active/active databases or automatic regional failover.

Provider-specific failover (RDS Multi-AZ, Aurora cluster failover, Cloud SQL
HA, etc.) is in scope **as one configuration of this contract**, on the rule
that the managed service provides a single writable endpoint after promotion
and fences the previous primary before it can re-attach. The Server has no
provider-specific code path; it talks to whatever connection the operator
gives it.

Active/active databases, hands-free regional failover, RPO=0 cross-writer
replication, and broad SLA promises remain support-led.

## Rationale

Two Server properties make a narrow self-serve HA contract possible:

- **The workflow database is the correctness substrate.** Every supported
  promise (claim fencing, lease expiry, schedule fire dedup, history
  append, build-id rollouts) is durable in the database. A managed-database
  failover that preserves the published RPO preserves every guarantee. The
  Server never returns success for a write that has not committed, so callers
  cannot be misled by an in-flight failover.
- **Every API node is interchangeable.** Each native node runs the API and its
  maintenance loop (timers, schedules, repair and retention) in one process,
  and nodes coordinate through the database. There is no Redis, queue worker,
  or singleton scheduler to fail over. The rehearsal proves that a durable
  schedule keeps its exact run count while both nodes run maintenance and
  across a stop and restart of every node.

The HA shape is:

- 2 or more native API nodes behind a stateless load balancer (per the
  small-cluster contract), each with a unique `DW_SERVER_ID`;
- one shared external MySQL or PostgreSQL writable endpoint, optionally
  fronted by RDS Multi-AZ, Aurora HA, Cloud SQL HA, Patroni, ProxySQL,
  RDS Proxy, or a session-mode PgBouncer for connection-level failover;
- external SDK workers that talk to the load-balanced API endpoint.

## Operator Contract

When a deployment claims the single-region HA contract, the published
runbook must state at minimum:

- the database service's promotion mechanism (Multi-AZ, Aurora cluster
  failover, Cloud SQL HA, Patroni, etc.), the published RPO, and the
  expected promotion latency window;
- whether a connection proxy (RDS Proxy, ProxySQL, PgBouncer) sits
  between the API nodes and the database, and the proxy's switchover
  behavior on primary promotion;
- the load balancer's health-check endpoint, interval, and removal
  threshold (must be `/api/ready`, not `/api/health` alone; see the
  load-balancer rules below);
- the credentials and procedure to fence the failed database primary
  before it can re-attach as a secondary;
- the frequency and last-run timestamp of the failover rehearsal
  (see [Exact-artifact Rehearsal](#exact-artifact-rehearsal)).

Per-node configuration continues to follow the small-cluster contract:

- set a unique `DW_SERVER_ID` for each API node;
- run the same image digest, auth tokens or signature keys, and payload codec
  configuration on every node;
- set `DB_CONNECTION=mysql` or `DB_CONNECTION=pgsql` with one external
  database endpoint shared by all nodes;
- keep the database private to the deployment;
- prepare or upgrade the schema with the image's explicit schema commands
  before nodes start; a node never changes its schema on start.

The HA contract does not introduce a new environment contract; it is the
small-cluster contract plus rehearsed failover behavior plus the
load-balancer rules below.

## Load-Balancer, Readiness, and Traffic-Shift Rules

The load balancer in front of the API nodes is the single decision
point for traffic admission during a failover. Operators MUST wire it
as follows:

- Use **`GET /api/ready`** as the health/readiness check. Do not use
  `/api/health` alone. `/api/health` only proves the process is
  serving HTTP; `/api/ready` proves the node can use its durable database,
  that the schema is the one the binary expects, and that its maintenance
  loop is running. During a database outage, `/api/ready` fails on every
  node; that is the correct signal, and the load balancer MUST NOT fall back
  to a stale "last known good" roster.
- Keep `/api/ready` out of liveness probes. A database outage or a stalled
  maintenance tick fails readiness on every node, and a liveness probe on it
  would restart them all.
- Use a check **interval of 5–10 seconds** and a removal threshold of
  2–3 consecutive failures. Smaller intervals shorten recovery time;
  choose the threshold to balance database-outage removal time against
  transient connection resets during substrate promotion.
- Do **not** require sticky sessions. Worker registration, workflow
  task polling, and workflow task completion all flow through any
  API node; the small-cluster smoke proves an external worker can
  poll `server-a` and complete on `server-b`.
- During a database failover, readiness fails on every node
  simultaneously. The load balancer MUST tolerate the all-down
  state; it returns a `5xx` to clients and the Server does not need
  manual draining. Give clients an HTTP timeout above about 35 seconds:
  a write waiting out a database stall can take that long before it answers
  `503 storage_unavailable`.
- After substrate recovery, the first node to pass `/api/ready` is
  the readiness anchor. The load balancer admits it on its next
  check interval; remaining nodes follow as their connections
  recover.

### Recommended traffic-shift sequence during a failover

The Server does not require any of the following steps to be run
manually during a managed failover; they are the recommended
operator sequence for verifying recovery before declaring traffic
restored:

1. Watch `/api/ready` from outside the load balancer. Wait for at
   least one API node to return 200.
2. Read `/api/cluster/info` through the load balancer with an admin
   token and confirm it reports the expected Server version.
3. Issue `POST /api/worker/register` for a probe worker through the
   load-balanced endpoint and confirm 2xx.
4. Resume external traffic and watch task throughput resume from the
   metrics surface in
   [Multi-Node Requirements](https://github.com/durable-workflow/workflow/blob/main/docs/deployment/multi-node-requirements.md).

## Failover Behavior by Event

The engine contract in
[`workflow#docs/deployment/ha-failover.md`](https://github.com/durable-workflow/workflow/blob/main/docs/deployment/ha-failover.md)
names the engine guarantees. The operator contract on the native Server is:

| Event | Operator-visible behavior | Recovery bound (after the substrate or node is back) |
| --- | --- | --- |
| Managed-database failover | Writes fail with `503 storage_unavailable` and are not silently buffered. Reads fail. `/api/ready` reports `not_ready` with the database check failed on every API node. No acknowledged work is lost. | Connection-pool reconnect, plus one maintenance tick, plus one long-poll timeout (default 30s, max 60s) for in-flight pollers. |
| API node loss (1 of N) | Load balancer removes the failed node within its readiness interval. A worker retrying the interrupted workflow, activity, or query poll with the same `poll_request_id` receives that poll's still-live lease without spending admission or dispatch budget. A different concurrent poll ID never receives the observed attempt. Clients without coordinated poll request IDs retain normal lease-expiry recovery. | Load-balancer readiness interval (operator-controlled, typically 5–10s), plus the client retry interval for coordinated polls. |
| Worker loss | Tasks held by the failed worker pause until their lease expires. Other workers continue claiming their own tasks. The Server never mutates run status to "recover" from worker loss. | The task's configured lease, plus one maintenance tick. |
| Restart of every API node | Timers, schedule fires, timeout enforcement and retention pause while no node runs. They resume on the first maintenance tick after a node returns; a schedule keeps its exact run count. | Node restart latency, plus one maintenance tick. |

These bounds hold whether or not the database failover was planned. They do
**not** include the managed service's own promotion latency, the load
balancer's reconfiguration latency, or DNS propagation.

## Split-Brain Prevention

The contract requires the operator to preserve two invariants. The
Server's last-line defenses (per-row claim locks, lease holder
checks, per-schedule row lock on fire) reduce the impact of a
temporary violation, but the contract is built on these invariants
holding:

- **One writable database endpoint, always.** Managed failover MUST
  fence the previous primary (revoke write user, demote with
  `read_only=on`, sever replication, or restore from a known-good
  snapshot) before it can re-attach. RDS Multi-AZ, Aurora cluster
  failover, Cloud SQL HA, and Patroni all do this by construction;
  custom replication topologies MUST do it explicitly.
- **Acknowledged writes are durable.** The Server never returns a
  `2xx` for a write that has not committed. Any acknowledged start,
  signal, update, claim, completion, or schedule fire is durable
  through every event class above.

## Exact-artifact Rehearsal

The rehearsal qualifies the native Server: two API nodes on one database
behind a load balancer, each running the API and its maintenance.

The reusable baseline rehearsal is
`scripts/conformance/single-region-failover-published-artifacts.sh`, backed by
`docker-compose.failover-rehearsal.yml`. It requires an explicit public server
tag or digest, pulls it, resolves every runtime image to a repository digest,
and then launches only those immutable references. The Compose file has no
build section or product-source bind mount. The runner refuses local, rolling,
or non-public server references before any topology starts.

Run it from a clean host with Docker Engine, Docker Compose v2, Python 3.11 or
newer, and public registry access:

```bash
DW_SERVER_IMAGE=ghcr.io/durable-workflow/server:<released-version> \
  scripts/conformance/single-region-failover-published-artifacts.sh \
  --result-dir ./failover-result
```

Native images also require Docker Buildx and a GitHub CLI that supports `gh attestation verify`
and `--deny-self-hosted-runners`; `GH` can select its executable. The host
inspector checks the exact OCI index, platform manifest and configuration digest, native entrypoint,
source/release/build labels, and signed provenance for that exact image,
repository, workflow, tag, source commit and build run. It records
`artifacts.native_server_identity`. Its `release_version` comes from the
verified release tag; serving-version and recovery observations remain part of
the later runtime phases. It neither invokes PHP nor invents Composer package
records for a native image.

For native images, the requested registry tag must match the verified release
version (`native-` is removed from historical Git tag names). The current registry tag must still
resolve to the inspected index. The checked-out and current remote Git tag must
both peel to the recorded source commit. Unknown or mixed implementation
identities are refused before any in-image inspection.

A PHP Server 2.x image is refused: the image selector refuses a 2.x tag, and the
inspector refuses a recognized PHP image named by digest. Passing the artifact
inspector supplies only the provenance phase: every topology and recovery cell
is still required before the complete rehearsal can pass. An inspector-only
check does not qualify native failover.

The runner acts as the worker over HTTP. It registers each worker and sends the
`registration_token` that registration returned on every lease request, so the
nodes run at the default `DW_WORKER_LEASE_CREDENTIAL=required`. Native publishes
no `single_region_failover_contract` in cluster info; the runner owns the
public run-status table and verifies the configured workflow-task lease from a
real claim's `lease_expires_at`.

The runner connects to all three published endpoints through `127.0.0.1` by
default. When the runner itself is in a container that controls a Docker daemon
through a mounted socket, set `DW_FAILOVER_CONNECT_HOST` to the Docker host
gateway hostname or IP:

```bash
DW_SERVER_IMAGE=ghcr.io/durable-workflow/server:<released-version> \
DW_FAILOVER_CONNECT_HOST=host.docker.internal \
  scripts/conformance/single-region-failover-published-artifacts.sh \
  --result-dir ./failover-result
```

The override is one hostname, IPv4 address, or IPv6 address, without a URL
scheme, path, or port. The runner adds IPv6 URL brackets when needed. Port
publication remains independently configurable with
`DW_FAILOVER_SERVER_A_PORT`, `DW_FAILOVER_SERVER_B_PORT`, and
`DW_FAILOVER_LB_PORT`.

The bounded CI invocation runs the same required failure cells with the
contract recovery limits and uploads
`single-region-failover-result.json`. Public CI runs it weekly and on manual
dispatch. Provider-specific rehearsals should invoke the same scenario and
result contract while replacing the Compose stop/start actions with the
provider's promotion API.

The rehearsal:

- proves a database interruption completes without any
  acknowledged-write loss. The test starts a long-running workflow,
  triggers the database failover, and asserts the workflow resumes
  from the last committed history record after promotion. Any
  acknowledged write before the failover must be present after
  promotion. The runner completes under the original workflow-task lease when
  it remains live. If database recovery crosses the advertised expiry, it
  verifies the original owner receives the typed `lease_expired` fence, then
  measures a separately bounded replacement-worker reclaim and exactly-once
  completion. While the database is down, readiness reports `not_ready` with
  the database check failed.
- proves losing one API node mid-traffic does not produce
  acknowledged-write loss. The test claims a workflow task through one node,
  stops that node, and accepts shared-endpoint traffic only when the workflow
  and run identity match and the public run-status fields consistently describe
  a nonterminal run. It then completes the acknowledged task through the
  surviving node and verifies the same run reaches `completed`. On failure, the
  result retains the last redacted run description together with Compose state
  and bounded load-balancer and survivor logs.
- proves worker lease loss preserves the running workflow until the configured
  lease expires, then reclaims and completes it without mutating workflow input.
  An exact repeat of the recorded completion is refused or acknowledged as
  `already_completed` without effect, and the lost worker's completion under
  its old lease is refused.
- proves a durable schedule keeps its exact run count across a stop and restart
  of every API node while both nodes run maintenance. The test creates a
  schedule limited to two runs, observes one fire with both nodes running,
  stops both nodes past the next interval, starts them again, and asserts the
  second fire arrives within the recorded bound and no third fire follows.

The result uses schema `durable-workflow.v2.single-region-failover.result` and
records, for the operator's recovery packet:

- the elapsed wall-clock recovery time for each event class;
- the observed substrate behavior (no acknowledged-write loss,
  bounded traffic removal interval on API node loss, bounded resume latency
  of schedules after every node restarts);
- the configuration of the database, API nodes and load balancer at the time
  of the rehearsal so the evidence is reproducible;
- the requested image references, resolved repository digests, runtime image
  IDs, Docker/Compose/Python versions, and a hash of the normalized Compose
  configuration;
- resolved probe endpoints, Compose service state, published-port mappings,
  and bounded readiness observations when topology startup fails;
- every phase outcome, readiness transition, workflow/run/task/schedule
  identity, duplicate/loss assertion, measured recovery time, and bound
  verdict.

The baseline uses one MySQL container to exercise the engine-visible outage
class; it does not claim to validate a cloud provider's promotion mechanism or
promotion time. An operator claiming managed MySQL or PostgreSQL HA
must retain provider-native promotion evidence alongside this result.

A deployment that has not run the rehearsal is not yet self-serve
under this contract; it remains support-led until the rehearsal
evidence is recorded in the operator's recovery packet and refreshed
on the cadence published in the
[Operator Operating Envelope](https://durable-workflow.github.io/docs/2.0/operator-operating-envelope).

## Boundary Against Unsupported HA Claims

The single-region HA contract is intentionally narrow. The following
remain **outside** it and continue to require a support-led design
pass; the topology itself is part of the product risk:

- Active/active multi-writer database topologies (no engine primitive
  models conflict-free claim fencing across two writable substrates).
- Automatic or hands-free regional failover. Active/passive
  multi-region with operator-driven regional failover lives in
  [`docs/multi-region-validation.md`](multi-region-validation.md);
  hands-free is not in that contract either.
- Synchronous cross-region database replication (RPO=0).
- Engine-enforced region-pinned task queues as a routing axis.
- Multi-cluster Helm topologies and provider-specific managed-Kubernetes
  validation. The single-cluster self-serve Helm contract lives in
  [`docs/helm-validation.md`](helm-validation.md) and
  [`k8s/helm/durable-workflow/`](../k8s/helm/durable-workflow/); provider-specific
  or multi-cluster HA on top of it remains a support-led design pass.
- Strong "five-nines" or "zero-downtime" SLA promises beyond the
  bounded recovery times above. The contract is *bounded recovery
  during named events*, not an uptime promise that depends on the
  operator's database, network, and orchestrator choices.

The line is intentional: anything in this document is a self-serve
guarantee backed by the engine contract and the rehearsal evidence;
anything in the list above remains support-led. Marketing and SLA
language for self-hosted deployments MUST NOT cross that line
without dedicated validation.
