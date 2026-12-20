# Multi-Region Validation

This note records the public self-serve contract for running the standalone
Durable Workflow Server across regions. The contract is deliberately narrow:
it documents one supported topology — **active/passive with operator-driven
regional failover** — and pins the boundaries that the engine actually
enforces. Active/active and automatic regional failover remain outside the
self-serve boundary.

This document is the server-side view of the workflow library contract in
[`durable-workflow/workflow#docs/deployment/multi-region.md`](https://github.com/durable-workflow/workflow/blob/main/docs/deployment/multi-region.md).
The library contract names the engine guarantees; this document names the
operator contract for the published native Server image and Compose recipes.

The single-region HA contract (managed-database failover, API-node loss,
worker loss, and a restart of every API node inside one region) is
documented separately in
[`docs/ha-failover-validation.md`](ha-failover-validation.md). The
multi-region contract assumes the single-region HA contract holds inside
the active region and does not duplicate its rules.

## Decision

Proceed with a narrow active/passive multi-region contract.

The first public multi-region shape is:

- One **active region** running the validated single-region or
  small-cluster contract: 1+ native API node(s), each running its maintenance
  in process, on shared MySQL or PostgreSQL, with external workers.
- One **standby region** holding an asynchronously replicated standby
  database and stopped native API nodes.
- A **regional failover** that promotes the standby database, starts the
  standby region's API nodes, switches worker and operator endpoints, and
  shifts external traffic. The operator performs it, not the Server.
- A **failback** that runs the same sequence in reverse once the original
  region returns to service, with the recovered primary fenced before
  re-attaching as a standby.

Do not document active/active multi-region, automatic regional failover,
synchronous cross-region replication, cross-region active visibility, or
region-pinned task queues as supported until those paths have dedicated
validation.

## Rationale

The server's correctness substrate is the workflow database. Every
guarantee the server publishes — claim fencing, lease expiry, scheduler
correctness, rollout safety, mixed-build admission, deployment lifecycle
state, build-id rollouts — assumes a single writable workflow database.
That assumption is compatible with active/passive across regions because
the standby is read-only until it is promoted; it is not compatible with
active/active across regions because two writers cannot share these
guarantees without a multi-master substrate the engine does not model.

Every native API node runs maintenance (timers, schedules, repair and
retention) against the database it connects to. That is the other boundary
that keeps active/passive narrow: the standby region's nodes stay stopped
until its database is promoted, and the failed region's nodes stay stopped
or fenced from the database after failover. Nodes in two regions writing two
databases would each believe they own the deployment.

Active/active is **explicitly deferred** because it would require:

- a multi-master workflow database with conflict-free claim fencing;
- maintenance (schedules, timers, retention) that coordinates across two
  writable databases without duplicate fires;
- rollout-safety, deployment-lifecycle, and build-id rollout admission
  paths that observe both regions' fleet snapshots simultaneously.

None of those exist as engine primitives today. Publishing active/active
as a self-serve shape would silently weaken every guarantee the existing
contracts make.

## Operator Contract

When a deployment claims this multi-region contract, the published
runbook must state at minimum:

- which region is currently active and how to discover that
  programmatically (e.g. DNS, traffic-management endpoint,
  `/api/cluster/info` on the active load balancer);
- the asynchronous replication topology between active and standby
  databases, including the configured RPO and the replication-lag
  alerting threshold;
- the list of containers running in each region in steady state: at a
  minimum, the active region's API nodes, and no API node connected to the
  standby database;
- the worker endpoint configuration so workers can be redirected to the
  standby region without redeploying worker containers;
- the operator runbook for failover, failback, and split-brain
  prevention, plus the credentials required to fence a recovered
  primary.

Per-region API and worker containers continue to follow the
single-region contract:

- set a unique `DW_SERVER_ID` for each API node, including standby-region
  nodes that are pre-provisioned but idle;
- use the same image digest, auth tokens or signature keys, `DW_SERVER_KEY`
  and payload codec configuration across both regions, so a promoted standby
  is interchangeable with the original active region;
- set `DB_CONNECTION` to point at the region-local database endpoint;
  failover swaps which endpoint is writable, not which environment
  variable each container reads;
- keep the database private to the deployment in every region;
- give external payloads a `local`-driver directory both regions can read
  (for example a replicated shared filesystem mounted at the same path), or
  accept that payloads written after the last replicated copy are lost with
  the failed region.

## Failover Sequence

The minimum sequence the engine relies on is the same one named in the
workflow library contract:

1. Stop write traffic to the failed region.
2. Confirm replication state against the published RPO.
3. Promote the standby database using its native promotion path.
4. Run any release-required schema command on the new primary
   (`schema-check` with the image you will start; `schema-upgrade` only when
   the release requires it).
5. Start the API nodes in the new active region and wait for `/api/ready`.
6. Switch worker endpoints to the new active API endpoint.
7. Switch operator and external traffic to the new active region.
8. Rebuild any derived projections or external visibility exports.

A failback runs the same sequence in reverse, with the recovered
primary fenced (revoke write user, demote with `read_only=on`, sever
replication, or restore from a known-good snapshot) before re-attaching
as a standby.

## CI Harness

Multi-region operation is validated as a **runbook contract**, not as a
container-level CI smoke. The harness for this contract is the
single-region small-cluster smoke (`docker-compose.small-cluster.yml`) and the
[single-region failover rehearsal](ha-failover-validation.md#exact-artifact-rehearsal),
plus an explicit failover-rehearsal acceptance test that operators run
against their own database replication topology before declaring the
deployment self-serve.

The rehearsal acceptance test, at minimum:

- proves the standby database can be promoted and passes `schema-check`
  with the running release;
- proves a worker re-registers against the promoted region's API
  endpoint and resumes claiming tasks;
- proves the promoted region's API nodes run maintenance (a due timer or
  schedule fires once) and the failed region's nodes do not reconnect;
- proves an in-flight workflow run resumes from the last replicated
  history record after promotion;
- records the elapsed RTO and the observed replication-lag RPO at the
  moment authority was withdrawn from the failed region.

A deployment that has not run that rehearsal is not yet self-serve under
this contract; it remains support-led until the rehearsal evidence is
recorded in the operator's recovery packet.

## Unsupported Until Proven

These remain outside the public multi-region support boundary:

- Active/active multi-region execution.
- Automatic or hands-free regional failover.
- Synchronous cross-region database replication (RPO=0).
- Cross-region active visibility, federated search attributes, or
  cross-region history merge.
- Region-pinned task queues or region-aware namespaces as a routing
  axis enforced by the engine.
- Multi-cluster Helm topologies and active/active cross-region database
  topologies. The single-cluster self-serve Helm contract lives in
  [`docs/helm-validation.md`](helm-validation.md); provider-specific
  managed-database failover *inside* one region (RDS Multi-AZ, Aurora cluster
  failover, Cloud SQL HA, and equivalents) is supported by the single-region
  HA contract in [`docs/ha-failover-validation.md`](ha-failover-validation.md).
- Strong cross-region SLA promises beyond the documented active/passive
  failover behavior.

These continue to require a support-led design pass; the topology
itself is part of the product risk.
