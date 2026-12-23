# Small Cluster Validation

This note records the support boundary and CI harness for clustered Native
Server deployments without Kubernetes. The contract is deliberately narrow: a
few replicas on one external database, without broad HA, multi-region or
provider-failover promises. On Kubernetes, use the
[Helm chart](../k8s/helm/durable-workflow/README.md).

## Supported Shape

- 2 or 3 Native Server replicas behind a stateless L4 or L7 load balancer.
- External MySQL or external PostgreSQL as the one shared durable database.
  SQLite is not a clustered persistence backend.
- Each replica runs the API and the maintenance loop in one process. There is
  no Redis, queue worker, scheduler or separate maintenance runner.
- The schema is prepared once, before any replica starts, with the image's
  `schema-bootstrap` command. On MySQL, a scoped Server account may not be
  allowed to create the triggers for large groups of children. The Server works
  without them. A database administrator can add them from the output of
  `schema-checkpoint-ddl`, as in
  [`docker-compose.published.yml`](../docker-compose.published.yml).
- External SDK workers scale independently of the replicas.

## Rationale

Worker registration, workflow history, task rows, task leases, namespaces and
search attributes all live in the database. Workflow, activity and query task
polling use durable task rows as the lease source of truth, so a load balancer
needs no sticky sessions for poll, heartbeat, complete or fail requests. A
task leased through one replica can be completed through another.

Native never upgrades its schema on start. A replica whose binary expects a
newer schema refuses with `native_schema_upgrade_required` and stays unready,
so a load balancer that routes on `/api/ready` keeps traffic on replicas that
match the database.

## Upgrades

- **Patch releases within one Native minor line** keep the schema. Replace the
  replicas one at a time; mixed patch versions serve the same database during
  the roll.
- **A release whose notes announce a schema change** is a stop-the-world
  upgrade. Stop every replica, back up the database, run the new image's
  `schema-upgrade`, then start the replicas on the new image.
- To move a PHP 2.x deployment to Native, follow the
  [Native takeover runbook](rust-server-upgrade-takeover.md).

## CI Harness

[`docker-compose.small-cluster.yml`](../docker-compose.small-cluster.yml) and
`scripts/smoke-small-cluster.sh` run the shape above in the
[Small Cluster Smoke](../.github/workflows/small-cluster.yml) workflow, once on
MySQL and once on PostgreSQL. Each run starts:

- `schema-plan`, plus `schema-install` on MySQL, which prepare the schema once;
- two Native replicas, `server-a` and `server-b`;
- an nginx load balancer in front of them;
- MySQL or PostgreSQL as the shared database.

The `smoke` job runs the image that `docker-compose.published.yml` defaults to
(or a dispatched image). It checks `/api/health`, `/api/ready` and
`/api/cluster/info` through the load balancer, registers an external worker,
and starts workflows through the load balancer. It polls one workflow task on
`server-a` and completes it on `server-b`, then the reverse. A malformed
message-stream append through one replica is read back as a diagnostic through
the other. The node split is deliberate: it proves lease and completion state
survives crossing replicas without sticky sessions.

The `rolling` job starts both replicas on the older release of a published
patch pair (by default `3.52.0` to `3.52.1`, or the dispatched
`predecessor_image` and `successor_image`). It replaces `server-a`, runs tasks
in both directions across the mixed pair, then replaces `server-b` and runs a
final task. `/api/cluster/info` must report the predecessor's version before
each replacement and the successor's after it.

The harness stays plain Docker Compose. It does not prove the Helm chart's
Kubernetes contract, multi-region, automated database failover or SLA-grade HA.
The [Single-Region Failover rehearsal](ha-failover-validation.md)
(`docker-compose.failover-rehearsal.yml`) adds replica loss and recovery on
the same two-replica MySQL shape.

## Unsupported Until Proven

- SQLite clustered mode.
- Rolling across a schema change. Those releases are stop-the-world upgrades.
- Active/active multi-region deployments. Active/passive multi-region with
  operator-driven regional failover is documented in
  [`multi-region-validation.md`](multi-region-validation.md).
- Arbitrary process supervisors or orchestrators.
- Strong "five-nines" or "zero-downtime" SLA claims. Single-region failover
  behaviour has its own bounded contract in
  [`ha-failover-validation.md`](ha-failover-validation.md).

## Operator Contract

- Set a unique `DW_SERVER_ID` on each replica.
- Use the same `DW_AUTH_TOKEN` (and any role tokens) and `DW_SERVER_KEY` on
  every replica.
- Run the same image on every replica, except during a patch-level roll
  within one minor line.
- Set `DB_CONNECTION=mysql` or `DB_CONNECTION=pgsql` with one external
  database shared by every replica.
- Route only HTTP traffic through the load balancer, and route on
  `/api/ready`.
- Keep the database private to the deployment.
- Prepare or upgrade the schema with `schema-bootstrap` or `schema-upgrade`
  while no replica runs a different schema, never from a replica's start-up.
