# Durable Workflow Server Reference

Detailed self-hosting, HTTP API, authentication, deployment, and configuration
reference for [Durable Workflow Server](../README.md).

## Quick Start

### Official Image + SQLite

Use this path when you want to validate the published image without cloning the
repository or starting MySQL or Redis. The native image defaults to SQLite at
`/app/database/database.sqlite` and creates its schema on first start, in a
single container. Mount `/app/database` to keep the database across
restarts.

Pin an immutable version tag or digest for production change control.

```bash
export DW_SERVER_IMAGE="${DW_SERVER_IMAGE:-durableworkflow/server:3.75.0}"
export DW_AUTH_TOKEN=dev-token
docker volume create durable-workflow-sqlite

docker run --rm --name durable-workflow-server \
  -p 127.0.0.1:8080:8080 \
  -v durable-workflow-sqlite:/app/database \
  -e DW_AUTH_DRIVER=token \
  -e DW_AUTH_TOKEN="$DW_AUTH_TOKEN" \
  "$DW_SERVER_IMAGE"
```

The `schema-bootstrap` command is for MySQL, MariaDB and PostgreSQL; SQLite
needs no separate bootstrap or queue worker.

In another terminal:

```bash
curl http://localhost:8080/api/health
curl http://localhost:8080/api/ready
curl -H "Authorization: Bearer $DW_AUTH_TOKEN" \
  http://localhost:8080/api/cluster/info

curl -X POST http://localhost:8080/api/worker/register \
  -H "Authorization: Bearer $DW_AUTH_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Protocol-Version: 1.20" \
  -d '{"worker_id":"quickstart-worker","task_queue":"quickstart","runtime":"python","capability_manifest":{"local_activities":{"supported":false,"minimum_protocol_version":"1.20"},"worker_sessions":{"supported":false,"minimum_protocol_version":"1.20"},"sticky_execution":{"supported":false,"minimum_protocol_version":"1.20"}}}'
```

SQLite serves one node. Use MySQL or PostgreSQL for multi-node deployments.

#### SQLite mount identity

Mount the SQLite database's parent directory so the HTTP process can write both
the database and its journal files. For a custom `DB_DATABASE`, the nearest
existing parent must also allow that identity to create any missing directories.

The native image runs as UID/GID 1000:1000. When you run it with another
`--user`, or mount a host directory, give that identity write access to the
database's parent directory. Startup does not change the ownership or mode of
an existing operator-owned file or directory.

#### Read-only root filesystem

For a native Server with a read-only container root, keep the local payload
volume writable at `/app/storage`. With SQLite, also mount a writable `/tmp`
and keep the database's parent directory writable as described above. The
native schema-upgrade command only needs writable access to the database it
upgrades.

The [Helm chart](../k8s/helm/durable-workflow/README.md#read-only-root-filesystems)
configures the tested mounts for its standard deployments.

### Official Image + MySQL or PostgreSQL

Use this path to run the image against a MySQL or PostgreSQL database that you
run yourself. The database user needs no special rights. The Server waits until
the database accepts connections, and creates its tables on the first start.

With MySQL:

<!-- first-start:mysql -->
```bash
docker network create durable-workflow
docker run -d --name durable-workflow-mysql --network durable-workflow \
  -v durable-workflow-mysql:/var/lib/mysql \
  -e MYSQL_DATABASE=durable_workflow \
  -e MYSQL_USER=workflow \
  -e MYSQL_PASSWORD=choose-a-password \
  -e MYSQL_RANDOM_ROOT_PASSWORD=yes \
  mysql:8.4
docker run -d --name durable-workflow-server --network durable-workflow \
  -p 127.0.0.1:8080:8080 \
  -e DW_AUTH_TOKEN=dev-token \
  -e DB_CONNECTION=mysql \
  -e DB_HOST=durable-workflow-mysql \
  -e DB_DATABASE=durable_workflow \
  -e DB_USERNAME=workflow \
  -e DB_PASSWORD=choose-a-password \
  "$DW_SERVER_IMAGE"
```
<!-- /first-start:mysql -->

With PostgreSQL:

<!-- first-start:postgres -->
```bash
docker network create durable-workflow
docker run -d --name durable-workflow-postgres --network durable-workflow \
  -v durable-workflow-postgres:/var/lib/postgresql \
  -e POSTGRES_DB=durable_workflow \
  -e POSTGRES_USER=workflow \
  -e POSTGRES_PASSWORD=choose-a-password \
  postgres:18
docker run -d --name durable-workflow-server --network durable-workflow \
  -p 127.0.0.1:8080:8080 \
  -e DW_AUTH_TOKEN=dev-token \
  -e DB_CONNECTION=pgsql \
  -e DB_HOST=durable-workflow-postgres \
  -e DB_DATABASE=durable_workflow \
  -e DB_USERNAME=workflow \
  -e DB_PASSWORD=choose-a-password \
  "$DW_SERVER_IMAGE"
```
<!-- /first-start:postgres -->

If the Server doesn't start, `docker logs durable-workflow-server` says what is
wrong and what to do.

### Official Image + Compose

Use this path when you want a source-free stack: the native server backed by
MySQL. The same Compose file supports local development and single-node
production; the difference is the environment you provide and the operational
care around persistence, backups, and upgrades.

Image selection:

- The checked-in Compose file defaults to the current native release, pinned
  by its `x-server-image` default.
- `DW_SERVER_IMAGE=ghcr.io/durable-workflow/server:<server-version>`
  selects the same release line from GitHub Container Registry.
- `DW_SERVER_IMAGE=durableworkflow/server@sha256:...` pins an exact image
  digest for production change control.

#### Local Development Compose

This recipe is for one developer machine or internal non-production testing. It
runs the native server with MySQL in named volumes, publishes only the API port
and only on `127.0.0.1`, and uses the shared `DW_AUTH_TOKEN` for quick
verification. Compose refuses to start until `DW_AUTH_TOKEN` is set.

```bash
curl -fsSLO https://raw.githubusercontent.com/durable-workflow/server/main/docker-compose.published.yml

export DW_AUTH_TOKEN=dev-token

docker compose -f docker-compose.published.yml up -d --wait
```

Verify health, readiness, cluster discovery, and worker registration:

```bash
curl http://localhost:8080/api/health
curl http://localhost:8080/api/ready
curl -H "Authorization: Bearer $DW_AUTH_TOKEN" \
  http://localhost:8080/api/cluster/info

curl -X POST http://localhost:8080/api/worker/register \
  -H "Authorization: Bearer $DW_AUTH_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Protocol-Version: 1.20" \
  -d '{"worker_id":"compose-worker","task_queue":"compose","runtime":"python"}'
```

To open the [operator UI](#operator-ui-waterline) on the same machine, turn it
on and start the stack again. Then go to `http://localhost:8080/waterline/` and
sign in with `DW_AUTH_TOKEN`:

```bash
export DW_WATERLINE_ENABLED=true

docker compose -f docker-compose.published.yml up -d --wait
```

#### Single-Node Production Compose

This recipe is for a small self-hosted deployment on one Docker host. It keeps
MySQL in a named volume, persists the native server's local payload storage in
`server_storage`, exposes only the API port, and expects a strong shared token,
role-scoped credentials and an exact image tag or digest.

Create a production env file outside source control:

```env
DW_SERVER_IMAGE=durableworkflow/server:<server-version>
SERVER_PORT=8080
# Loopback by default. Use a protected private interface for the reverse proxy.
SERVER_BIND_ADDRESS=127.0.0.1

DB_DATABASE=durable_workflow
DB_USERNAME=workflow
DB_PASSWORD=replace-with-random-password
DB_ROOT_PASSWORD=replace-with-random-root-password

DW_AUTH_DRIVER=token
# Native requires a shared token and accepts it for every role; keep it secret.
DW_AUTH_TOKEN=replace-with-random-shared-token
DW_WORKER_TOKEN=replace-with-worker-token
DW_OPERATOR_TOKEN=replace-with-operator-token
DW_ADMIN_TOKEN=replace-with-admin-token
```

Start the stack and run the same readiness checks:

```bash
docker compose --env-file durable-workflow.prod.env \
  -f docker-compose.published.yml up -d --wait

curl http://localhost:8080/api/health
curl http://localhost:8080/api/ready
curl -H "Authorization: Bearer $(grep '^DW_ADMIN_TOKEN=' durable-workflow.prod.env | cut -d= -f2-)" \
  http://localhost:8080/api/cluster/info
```

Register SDK workers with `DW_WORKER_TOKEN` and send operator traffic with
`DW_OPERATOR_TOKEN`. Operator and admin credentials may also call
`/api/worker/register` for diagnostic worker registration, while heartbeats,
task polling, task completion, and orderly self-deregistration remain
worker-token endpoints. Put TLS, request logging, and public routing in a
reverse proxy in front of the API container; do not expose the MySQL
service.

Persistence and backups:

- `mysql_data` is the durable workflow state. Back it up before every image
  upgrade and on a regular schedule.
- `server_storage` holds the native server's local external payload objects.
  Back it up with `mysql_data`; a recovery point needs both.
- Keep a copy of the exact env file and image reference with each backup so a
  restore uses the same auth, database, and image contract.
- A namespace whose policy points `config.uri` at a directory outside
  `server_storage`, such as a shared mount, keeps its objects outside these
  volumes. Copy and verify that directory as part of the same recovery point.

Back up with the Server stopped, and restore into an empty database with
`--binary-mode`:

```bash
docker compose --env-file durable-workflow.prod.env \
  -f docker-compose.published.yml stop server
docker compose --env-file durable-workflow.prod.env \
  -f docker-compose.published.yml exec -T mysql \
  sh -c 'MYSQL_PWD="$MYSQL_PASSWORD" mysqldump -u"$MYSQL_USER" --single-transaction --quick --hex-blob --no-tablespaces --set-gtid-purged=OFF "$MYSQL_DATABASE"' \
  > durable-workflow-$(date +%Y%m%d%H%M%S).sql
docker compose --env-file durable-workflow.prod.env \
  -f docker-compose.published.yml up -d --wait
```

Review dump errors even if the command exits successfully, and verify each
recovery point with a restore into an isolated replacement stack. Follow the
[complete self-hosted backup and restore procedure](self-hosted-backup-and-restore.md)
for the object manifest, restore order, `schema-check` and verification.

Upgrade order:

1. Back up MySQL and record the current image reference.
2. Change only `DW_SERVER_IMAGE` in the env file.
3. Run `docker compose --env-file durable-workflow.prod.env -f docker-compose.published.yml pull`.
4. Run `docker compose --env-file durable-workflow.prod.env -f docker-compose.published.yml up -d --wait`.
5. Confirm `/api/ready`, `/api/cluster/info`, and worker registration before
   shifting external traffic.

Patch releases within a minor line keep the schema, so the steps above are
enough. A release whose notes announce a schema change refuses to start on the
earlier schema (`native_schema_upgrade_required`). For that release, stop the
Server, back up, and run the new image's `schema-upgrade` once before step 4, as
[Upgrading the Server](upgrading.md) shows.

The image generates an internal runtime key automatically. Set `DW_SERVER_KEY`
only if your deployment needs that key to remain stable across container
replacement.

The published Compose smoke workflow runs this file in both `local` and
`production` profiles for amd64 and arm64. The `local` profile validates the
single-token development recipe; the `production` profile validates role-scoped
worker/admin tokens with backward-compatible auth disabled.

### Small Cluster Status

Small clustered deployments without Kubernetes are validated as a narrow public
support boundary, not as a general HA promise. The supported shape is 2 or 3
native API replicas behind a stateless load balancer on one external MySQL or
PostgreSQL database, with independently scaled external SDK workers. Each
replica runs the API and its maintenance (timers, schedules, repair and
retention) in one process and coordinates through the database, so the shape
has no Redis, queue worker, scheduler or bootstrap process. The first replica on
an empty database creates the tables. Route the load balancer on `/api/ready`;
sticky sessions are not required.

Replacing replicas one at a time is supported between patch releases of one
native minor line, which share a schema. A release that changes the schema is
stop-the-world: stop every replica, back up, run `schema-upgrade`, then start
the new replicas. SQLite, active/active multi-region and provider-specific
failover semantics are outside this contract.

The CI harness in `docker-compose.small-cluster.yml` runs the MySQL and
PostgreSQL variants: two replicas, the load balancer, health, readiness and
cluster-info checks through the load balancer, external worker registration,
and a workflow-task poll on one replica followed by completion on the other.
Its rolling job replaces the replicas one at a time across a published patch
pair and runs tasks across the mixed pair in both directions.
The [Single-Region Failover rehearsal](ha-failover-validation.md#exact-artifact-rehearsal)
(`docker-compose.failover-rehearsal.yml`) runs the same two-replica shape on
MySQL through database, node and worker failures. The support boundary and
harness details live in
[`small-cluster-validation.md`](small-cluster-validation.md).

### Multi-Region Status

Active/passive multi-region with operator-driven regional failover is a
self-serve contract. One region runs the validated single-region or
small-cluster shape. A standby region holds an asynchronously replicated
standby database and stopped native replicas. Failover promotes the standby database, runs any
release-required schema command, then starts the replicas in the promoted
region. Active/active multi-region, automatic regional failover, and
synchronous cross-region replication remain support-led. The contract,
operator runbook, and rehearsal expectations live in
[`multi-region-validation.md`](multi-region-validation.md).

### Docker Compose

```bash
# Clone the repository
git clone https://github.com/durable-workflow/server.git
cd server

# Start Native with a local development credential
export DW_AUTH_TOKEN=dev-token
docker compose up -d --wait

# Verify
curl http://localhost:8080/api/health
curl http://localhost:8080/api/ready
```

Use Docker Compose v2.20 or later. The default project
`durable-workflow-server-native-dev` uses the published Native stack and creates
its own volumes. To move the database of a PHP Server, see
[From the PHP Server](upgrading.md#from-the-php-server).

### Using the CLI

```bash
# Install the current stable CLI
curl -fsSL https://durable-workflow.com/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
```

```bash
# Start a workflow
dw workflow start --type=my-workflow --input='{"name":"world"}'

# List workflows
dw workflow list

# Check server health
dw server health
```

## Getting Started: End-to-End Workflow

This walkthrough shows the full lifecycle using `curl` — start the server,
create a workflow, poll for tasks, and complete them. Any HTTP client in any
language follows the same steps.

Set role tokens for convenience (or set `DW_AUTH_DRIVER=none` in
`.env` to skip auth during development). If you only configure the legacy
`DW_AUTH_TOKEN`, use the same value for each variable below.

```bash
export ADMIN_TOKEN="your-admin-token"
export OPERATOR_TOKEN="your-operator-token"
export WORKER_TOKEN="your-worker-token"
export SERVER="http://localhost:8080"
```

### 1. Check Server Health

```bash
curl $SERVER/api/health
```

```json
{"status":"serving","timestamp":"2026-04-13T12:00:00Z"}
```

### 2. Create a Namespace (or Use the Default)

The bootstrap seeds a `default` namespace. To create a dedicated one:

```bash
curl -X POST $SERVER/api/namespaces \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Durable-Workflow-Control-Plane-Version: 2" \
  -d '{"name":"my-app","description":"My application namespace","retention_days":30}'
```

Namespaces use an explicit history-retention mode. `bounded` is the default and
requires `retention_days` between 1 and 365. Protected namespaces can retain
terminal history until an authorized delete or archive request:

```bash
curl -X POST $SERVER/api/namespaces \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Durable-Workflow-Control-Plane-Version: 2" \
  -d '{"name":"protected","retention_mode":"forever"}'
```

### 3. Start a Workflow

Caller-supplied workflow IDs can use periods within an ID. Native refuses `.`
and `..` as complete workflow IDs because HTTP treats them as path segments
with special meaning. This applies to starts, explicit child IDs, standalone
activity IDs that identify a host workflow, and new history imports.

```bash
curl -X POST $SERVER/api/workflows \
  -H "Authorization: Bearer $OPERATOR_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Control-Plane-Version: 2" \
  -d '{
    "workflow_id": "order-42",
    "workflow_type": "orders.process",
    "task_queue": "order-workers",
    "input": ["order-42", {"rush": true}],
    "execution_timeout_seconds": 3600,
    "run_timeout_seconds": 600
  }'
```

```json
{
  "workflow_id": "order-42",
  "run_id": "abc123",
  "workflow_type": "orders.process",
  "status": "pending",
  "outcome": "started_new"
}
```

<a id="json-input"></a>
**`input` in plain JSON.** A list holds the arguments. An object is the only
argument, so `"input": {"order_id": "order-42"}` is the same as
`"input": [{"order_id": "order-42"}]`. The workflow gets the values as sent:
names, spaces, empty texts and empty objects don't change. An object with
exactly `codec` and `blob`, or `codec` and `external_payload`, is a payload
envelope instead. The same holds for signals, queries, updates, standalone
activities, stream messages and the webhook bridge. A schedule's `input` must be
an envelope.

### 4. Register a Worker

Before polling, register the worker with the server:

```bash
curl -X POST $SERVER/api/worker/register \
  -H "Authorization: Bearer $WORKER_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Protocol-Version: 1.20" \
  -d '{
    "worker_id": "worker-1",
    "task_queue": "order-workers",
    "runtime": "python",
    "supported_workflow_types": ["orders.process"],
    "workflow_definition_fingerprints": {
      "orders.process": "sha256:..."
    },
    "supported_activity_types": ["orders.send-confirmation"],
    "capability_manifest": {
      "local_activities": {"supported": false, "minimum_protocol_version": "1.20"},
      "worker_sessions": {"supported": false, "minimum_protocol_version": "1.20"},
      "sticky_execution": {"supported": false, "minimum_protocol_version": "1.20"}
    }
  }'
```

`capability_manifest` is required starting at worker protocol 1.18. When
included, it must declare `local_activities`, `worker_sessions` and
`sticky_execution`. An entry with `supported: true` must set
`minimum_protocol_version` to at least the server's capability floor, and the
worker's request protocol must meet that declared version. An entry with
`supported: false` can omit the version. The server fills in the capability's
floor in the stored manifest. The response includes `registration_token` and
`heartbeat_interval_seconds`.

`runtime` names the SDK the worker is built on: `go`, `php`, `python`, `rust` or
`typescript`. A worker written without an SDK, for example with bash, curl and
jq, registers as `other`. Both can add `runtime_detail`, free text of at most
128 characters, such as `"bash 5.2, curl, jq 1.7"`. `GET /api/workers`,
`GET /api/task-queues/{taskQueue}` and Waterline show it beside the runtime.
The Server doesn't interpret it. It refuses control, zero-width and
bidirectional-format characters with 422, but the rest is whatever the worker
wrote, so escape it before you show it in a page. `GET /api/cluster/info` lists
the accepted names as `worker_protocol.worker_runtimes`. A Server without that
member refuses `other`.

Keep the registration live with a heartbeat every `heartbeat_interval_seconds`
(10 by default):

```bash
curl -X POST $SERVER/api/worker/heartbeat \
  -H "Authorization: Bearer $WORKER_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Protocol-Version: 1.20" \
  -d '{"worker_id": "worker-1"}'
```

Without heartbeats the registration goes stale after a few missed intervals.
Polls then return `"task": null` with `"poll_status": "stale_worker_registration"`
until the worker sends a heartbeat or registers again. A poll that carries the
current `registration_token` counts as a heartbeat, so a worker that polls with
its token goes on after an outage. A registration that was superseded stays
over: its worker has to register again.

If the Server has no record of the worker, every worker route except the
activity task routes answers `worker_not_registered`. That happens after a
start with an empty database, after somebody deregistered the worker, or when
the Server deleted a registration without heartbeats
(`DW_WORKER_REGISTRATION_RETENTION_SECONDS`). Nobody else holds the ID then, so
the worker can register again. The result of an activity is still accepted.

A heartbeat doesn't end the worker's own held polls. Registering the same
`worker_id` again does: the earlier registration's polls return
`stale_worker_registration`. A heartbeat that reports a different process in
`process_metrics` ends only the polls that carry no `registration_token`.

**Registering a `worker_id` again** replaces the earlier registration. The
Server can't tell whether the process behind it has died, is the same process
coming back after an outage, or is still running beside the new one. So:

- Its workflow tasks return to the queue at once.
- An activity that was delivered but not admitted returns to the queue at
  once, without using an attempt.
- An activity attempt that had started keeps its lease. Until the lease ends
  it can be completed, failed, heartbeated and renewed with the
  `registration_token` that claimed it, or with the worker's current one. It
  isn't delivered again meanwhile.
- If that lease ends without a result, because the process did die, the
  activity's `retry_policy` decides, as for any expired lease: the next
  attempt is scheduled after its backoff, or the activity fails because that
  was its last attempt. See [Activity attempts](#activity-attempts).

The wait is the activity lease, 300 seconds unless `DW_ACTIVITY_TASK_TIMEOUT`
says otherwise, counted from the last heartbeat or renewal. A
`heartbeat_timeout` on the activity ends the attempt sooner.

An attempt an earlier registration started takes none of the new one's slots:
it doesn't count against its worker session's activity limit, and it doesn't
hold back a workflow task carried by an activity completion. It no longer
renews the worker session, which the new registration takes over. Its earlier
token opens nothing else: no poll, no workflow task, no other attempt.

Deregistering ends the attempts that registration started, under their retry
policy, and leaves an earlier registration's to their leases.
`DELETE /api/workers/{workerId}` ends every attempt under the ID.

Still give every process its own `worker_id`, for example the host or pod name
plus a value that is new at each start. Two processes that poll under one ID
take each other's work.

When a worker re-registers the same active `worker_id`, any advertised
workflow type must keep the same `workflow_definition_fingerprints` value. A
changed fingerprint is rejected with `workflow_definition_changed`; restart
the process with a new worker id before serving a changed workflow class.
Workers that omit fingerprints during re-registration cannot clear previously
stored fingerprints for workflow types they still advertise; the server keeps
the stored value until a new worker id is used.

Existing runs retain their original definition fingerprint, build pin, history
and deadlines. By default, the Server prefers a fresh eligible worker with the
recorded definition. When that definition is no longer available in the run's
namespace, queue, workflow type and build, a replacement definition can claim
the original task only when it advertises `workflow_entry_arguments_validation`,
and must pass the SDK's strict replay checks. This worker capability declares
pre-entry refusal without failing the business run; older worker implementations
do not gain it from their runtime or protocol version. `entry_validation_unavailable`
in `definition_routing` identifies a replacement that needs an SDK upgrade.
Use versioned
branches such as `get_version` for changes to durable commands. A different
source fingerprint alone is not proof of incompatible replay.

`DW_V2_PIN_TO_RECORDED_FINGERPRINT=false` removes the matching-source preference.
It does not remove build pins, namespace or queue isolation, workflow-type and
capability checks, immutable registration identity, lease fences or strict replay.
Run detail, run debug, repair responses and queue detail expose
`definition_routing`. `replay_required` is an allowed fallback, while
`blocked=true` means a due ready workflow task has no eligible definition route.
Repair can fix transport state; it cannot manufacture a compatible worker or
rewrite the original definition. Queue observations contain at most ten run
examples and explicitly report whether more ready runs exist.

### 5. Poll for Workflow Tasks

The server holds the connection open (long-poll) until a task is ready or
the timeout expires:

```bash
curl -X POST $SERVER/api/worker/workflow-tasks/poll \
  -H "Authorization: Bearer $WORKER_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Protocol-Version: 1.20" \
  -d '{
    "worker_id": "worker-1",
    "task_queue": "order-workers"
  }'
```

The response includes the task, its history events, and lease metadata:

```json
{
  "protocol_version": "1.20",
  "task": {
    "task_id": "task-xyz",
    "workflow_id": "order-42",
    "run_id": "abc123",
    "workflow_type": "orders.process",
    "workflow_task_attempt": 1,
    "lease_owner": "worker-1",
    "task_queue": "order-workers",
    "history_events": [
      {"sequence": 1, "event_type": "StartAccepted", "...": "..."},
      {"sequence": 2, "event_type": "WorkflowStarted", "...": "..."}
    ]
  }
}
```

### 6. Complete a Workflow Task

Replay history, execute logic, and return commands. To schedule an activity:

```bash
curl -X POST $SERVER/api/worker/workflow-tasks/task-xyz/complete \
  -H "Authorization: Bearer $WORKER_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Protocol-Version: 1.20" \
  -d '{
    "lease_owner": "worker-1",
    "workflow_task_attempt": 1,
    "commands": [
      {
        "type": "schedule_activity",
        "activity_type": "orders.send-confirmation",
        "task_queue": "order-workers",
        "arguments": {"codec": "avro", "blob": "wwHioz3/VYAiNwwCChBvcmRlci00MgA="}
      }
    ]
  }'
```

To complete the workflow (terminal command):

```bash
curl -X POST $SERVER/api/worker/workflow-tasks/task-xyz/complete \
  -H "Authorization: Bearer $WORKER_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Protocol-Version: 1.20" \
  -d '{
    "lease_owner": "worker-1",
    "workflow_task_attempt": 1,
    "commands": [
      {
        "type": "complete_workflow",
        "result": {"codec": "avro", "blob": "wwHioz3/VYAiNw4EDHN0YXR1cwoOc2hpcHBlZBB0cmFja2luZwoOVFJLLTEyMwA="}
      }
    ]
  }'
```

Command payloads are Avro payload envelopes (see step 7). The `arguments` blob
above encodes `["order-42"]`, and the `result` blob encodes
`{"status": "shipped", "tracking": "TRK-123"}`. A bare JSON `result` is refused
with HTTP 422.

### 7. Poll and Complete Activity Tasks

If the workflow scheduled activities, poll for them on the same (or different) queue:

```bash
# Poll
curl -X POST $SERVER/api/worker/activity-tasks/poll \
  -H "Authorization: Bearer $WORKER_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Protocol-Version: 1.20" \
  -d '{"worker_id": "worker-1", "task_queue": "order-workers"}'

# Complete (use task_id, activity_attempt_id and lease_owner from the poll response)
curl -X POST $SERVER/api/worker/activity-tasks/TASK_ID/complete \
  -H "Authorization: Bearer $WORKER_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Protocol-Version: 1.20" \
  -d '{
    "activity_attempt_id": "ATTEMPT_ID",
    "lease_owner": "worker-1",
    "result": {"codec": "avro", "blob": "wwHioz3/VYAiNwoiY29uZmlybWF0aW9uLXNlbnQ="}
  }'
```

Activity arguments and results are payload envelopes, not bare JSON values.
The polled task carries `arguments` as `{"codec": "avro", "blob": "..."}`, and
`result` must use the same form. `blob` is the base64 of the value's Avro
single-object encoding: `C3 01`, the CRC-64-AVRO fingerprint of the fixed
`durable_workflow.protocol.Value` schema, then the datum. The blob above
encodes the string `"confirmation-sent"`. A bare JSON `result` is refused with
HTTP 422 and `reason: unsupported_payload_codec`; JSON is the HTTP document
transport, not a payload codec.

### 8. Check Workflow Status

```bash
curl $SERVER/api/workflows/order-42 \
  -H "Authorization: Bearer $OPERATOR_TOKEN" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Control-Plane-Version: 2"
```

### 9. View Event History

```bash
curl "$SERVER/api/workflows/order-42/runs/abc123/history" \
  -H "Authorization: Bearer $OPERATOR_TOKEN" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Control-Plane-Version: 2"
```

### Supported Workflow Task Commands

| Command | Terminal | Description |
|---------|----------|-------------|
| `complete_workflow` | Yes | Complete workflow with a result |
| `fail_workflow` | Yes | Fail workflow with an error |
| `continue_as_new` | Yes | Continue as a new run |
| `schedule_activity` | No | Schedule an activity for execution |
| `start_timer` | No | Start a durable timer |
| `start_child_workflow` | No | Start a child workflow |
| `record_side_effect` | No | Record a non-deterministic value |
| `record_version_marker` | No | Record a version marker |
| `upsert_search_attributes` | No | Update search attributes |
| `signal_external_workflow` | No | Signal another workflow in the namespace (native) |
| `request_scope_cancellation` | No | Cancel a cancellation scope of this run (native) |

Retry and timeout fields are scoped to the command layer they control.
`schedule_activity` accepts activity `retry_policy`,
`start_to_close_timeout`, `schedule_to_start_timeout`,
`schedule_to_close_timeout`, and `heartbeat_timeout`; heartbeat, start, and
schedule-to-start budgets cannot exceed schedule-to-close or start-to-close
where those outer budgets are present. `start_child_workflow` accepts child
workflow `retry_policy`, `execution_timeout_seconds`, and
`run_timeout_seconds`; the run timeout cannot exceed the execution timeout.
<a id="activity-attempts"></a>

**Activity attempts.** An activity without a `retry_policy` is tried until it
succeeds. After a failed attempt it waits 1 second, then 2, 4, 8, 16, 32 and 64,
and from the eighth attempt on 100 seconds. This is also what happens when its
worker is lost or an attempt runs into its `start_to_close_timeout` or
`heartbeat_timeout`. It ends with:

- a failure that the worker reports as `non_retryable`, or whose type is in the
  policy's `non_retryable_error_types`;
- `max_attempts` in the policy. `1` means a single attempt;
- `schedule_to_close_timeout`, the limit for all attempts and waits together;
- `schedule_to_start_timeout`, if no worker takes the activity in time;
- a cancellation.

A policy may name only a part. Without `max_attempts` there is no limit, and
without `backoff_seconds` the waits above apply. A policy with `max_attempts`
and no `backoff_seconds` tries again at once. `DW_ACTIVITY_DEFAULT_MAX_ATTEMPTS`
gives the whole Server another default. The Server applies the default when it
schedules the activity: `retry_policy` in `ActivityScheduled` holds what the code
named, and `effective_retry_policy` beside it what applies. `max_attempts: null`
means no limit. A local activity runs inside the workflow task and has one
attempt unless its policy says otherwise.

History holds the first ten attempts of an activity one by one, and the last.
The event that ends the activity gives the number of attempts in
`activity.attempt_count` and the last error in `last_failure`; the last
`ActivityStarted` names the attempts in between in `attempts_not_recorded`. While
the activity is open, `last_failure` in the run's activities, and in
`retrying_activities` of the run itself, has the latest error and
`next_attempt_at`. When a worker is lost and the activity will be tried again,
the Server logs `activity_worker_lost` with the attempt and that time.

`non_retryable` is only a failure outcome flag on `fail_workflow` and
`fail_update`. HTTP transport retry policy is configured by clients outside the
workflow-task command payload.

`signal_external_workflow` (native, advertised as
`capabilities.signal_external_workflow`) signals another workflow in the
namespace by `workflow_id`, with an optional `run_id`, a `signal_name` and an
Avro `arguments` envelope. The completion delivers the signal on the target as
an HTTP signal is admitted, records `ExternalSignalRequested` and then
`ExternalSignalDelivered` or `ExternalSignalFailed` (`target_not_found`,
`target_closed` or `rejected`) at the command's sequence, and gives the sender
one workflow task to read the outcome. Replay reads the recorded outcome and
never sends the signal again. A worker holding a workflow task can therefore
signal any workflow in that task's namespace without the operator or admin
role an HTTP signal needs; the power is namespace-scoped, as in Temporal. The
`workflow-signal:` `request_id` prefix is reserved for these deliveries, and
HTTP signals that use it are refused with `422 request_id_reserved`. See the
[signal-external contract](contracts/signal-external-workflow.md).

`request_scope_cancellation` (native, advertised as
`server_capabilities.cancellation_scopes` version 1 and
`capabilities.cancellation_scopes`) cancels a cancellation scope that the
worker opened earlier in the run through `…/cancellation-scopes/open`. It
takes a `scope_id`, an optional `reason` and an optional
`cleanup_timeout_seconds` (1 to 3600, default 30). Activities, timers,
child workflows, prepared local activities and signal and condition waits
join a scope with `cancellation_scope_id`. The completion records the
scope's request and `ScopeCancellationRequested` at the command's sequence,
and leaves the run a workflow task. On that task the SDK prepares and
delivers the cancellation through `…/cancellation-scopes/prepare` and
`…/deliver`, at the await it interrupts or at a selection handle. Delivery
cancels the scope's open waits with their timeouts, fences its activities
and timers, and asks its child workflows to cancel, under each child's
`cancellation_policy`. A scoped activity under `abandon` is left running
until its own `schedule_to_close_timeout`, with an `abandoned` receipt. The
workflow keeps running. Recorded local activities stay refused. A child
receives a `cancellation-context/v1`; Native does not send v2. See the
[cancellation scope execution contract](contracts/cancellation-scope-execution.md).

While a run holds a cooperative cancellation request, a workflow task
completion may carry only these commands: `schedule_activity`,
`start_timer`, `record_local_activity`, `record_side_effect`,
`record_version_marker`, `upsert_memo`, `upsert_search_attributes`,
`signal_external_workflow`, `complete_workflow` and `fail_workflow`. They are
accepted both before the cancellation is delivered and during cleanup, because
a workflow can take such a step before the wait at which it sees the
cancellation. Any other command is refused with
`422 cancellation_cleanup_command_not_available`, and nothing is recorded.
If the cancellation was requested while the worker ran the task, the refusal
also ends that claim: the answer is `409 task_not_leased` with the reason in
`refused_reason`, and the task is offered again at once with the cancellation.
The worker drops the task and reports no failure for it.
An update's completion is answered with `409 update_queued_behind_wake`
instead: the update goes back to the queue, and the workflow gets a turn to see
the cancellation first. From that turn on, open updates are not delivered to
workers any more and close with the run.
A workflow can also open a cancellation scope until the cancellation is
delivered. The scope takes the run's request at once unless it is shielded,
so the workflow sees the cancellation at the first wait inside the scope.
Once the request's cleanup deadline has passed, every completion is refused.
A local activity cannot join a scope, so a scope's shielded cleanup records it
outside the scope, at the run's next authored sequence.

A request that arrives while the worker runs a local activity inside its
claim is delivered at that call's `local_activity` boundary: the next
sequence, which the call has not yet authored. Native holds no attempt for a
local activity, so the delivery cancels nothing; the worker stops its own
callback and records its cleanup after the boundary. A `local_activity`
boundary at an authored sequence must name a local activity that had not
resolved before the request.

A workflow task completion is fenced before its commands are judged. Once the
transport rules pass (a well-formed `lease_owner`, `workflow_task_attempt` and
command list), a completion whose claim the ownership guard refuses gets the
guard's 409, such as `workflow_task_attempt_mismatch`, `task_not_leased`,
`run_closed` or `lease_credential_mismatch`, even when its commands or
payloads would also be refused with 422. So a stale owner learns that its
claim was lost. The current owner, presenting its registration token, still
gets the 422.

## API Overview

### System
- `GET /api/health` — Health check: `status` and the database check
- `GET /api/ready` — Bounded readiness check: database schema (with its TLS guarantees), storage admission when enabled, and build qualification
- `GET /api/cluster/info` — Bounded server compatibility and capability discovery used by SDK and CLI preflight
- `GET /api/system/health` — Full rollout-safety health snapshot for the requested namespace, including check status, categories, routing-drain state, operator metrics, and structural limits
- `GET /api/system/metrics` — Server metrics including bounded stuck workflow-task diagnostics
- `GET /api/system/operator-metrics` — Full operator metrics snapshot (runs, tasks, backlog, repair, workers/fleet, backend, structural limits) for namespace-scoped rollout-safety coordination health
- `GET /api/system/operator-dashboard/bounded` returns dashboard aggregates without decoding fleet-wide histories. History-audit counts are `null` and `operator_metrics.history_audit_evaluation` is `not_requested`. Use `/api/system/operator-dashboard` or `/api/system/operator-metrics` when a full history audit is needed. Both dashboard routes need a `viewer`, `operator` or `admin` token, the control-plane version header and a namespace.
- `GET /api/system/operator-dashboard/bounded/workflow-types?workflow_types=<JSON array>` restricts workflow counts, trends, failures, waits and workflow alerts to the specified exact workflow types in the authenticated namespace. URL-encode the JSON array. An empty array selects no workflow types. Worker, queue and storage metrics retain their namespace scope. The response identifies both scopes and the aggregation windows in `workflow_scope`, `operator_metrics_scope` and `time_windows`.
- `GET /api/system/repair` — Task repair diagnostics
- `POST /api/system/repair/pass` — Run task repair sweep
- `GET /api/system/activity-timeouts` — Expired activity execution diagnostics
- `POST /api/system/activity-timeouts/pass` — Enforce activity timeouts
- `GET /api/system/external-payload-cleanup` — External-payload cleanup backlog, outcomes, and storage-failure diagnostics
- `POST /api/system/external-payload-cleanup/pass` — Retry one bounded namespace cleanup pass

Every `GET /api/system/*` route accepts a `viewer`, `operator` or `admin`
token. A runtime credential bound to a tenant still needs `admin` for every
`/api/system/*` route, reads included, because some system reads (repair
status, expired activity ids) cover every namespace; database credentials
cannot hold `admin`. Every `POST /api/system/*` route, including the passes, the backup hold
changes and the `POST` form of `/api/system/metrics`, needs an `admin` token.

- `GET /metrics` — Native only (Server #534). Prometheus text exposition of the requested namespace's task queue backlog, admission, retry pressure, schedule state and run and activity series, for Prometheus, KEDA and HPA adapters. See [Prometheus scrape and autoscaling](#prometheus-scrape-and-autoscaling).

`POST /api/system/repair/pass` accepts optional `connection`, `queue`,
`run_ids`, and `instance_id` filters. Set `respect_throttle=true` to
skip a pass during the configured interval after the preceding pass.
Native Server shares this interval across scopes within the same process.
Set `DW_V2_TASK_REPAIR_LOOP_THROTTLE_SECONDS` to a non-negative number
of seconds (default 5). Use 0 to disable the interval, or leave
`respect_throttle` off to bypass it for a request.

The native completion transport correction for [#1136](https://github.com/durable-workflow/server/issues/1136)
adds `limits.max_workflow_task_completion_bytes` to cluster discovery. It is the
actual cap on the complete encoded JSON HTTP request body for workflow-task
completion and activity continuation completion, including envelopes, metadata
and commands. The default is 33,554,432 bytes. `limits.max_payload_bytes` remains
the per-value and ordinary API request limit; a decoded argument sum does not
measure completion wire size. SDKs use the explicit optional field for those
two completion routes and preserve their conservative fallback when it is absent.
A positive integer smaller than the ordinary cap is still authoritative for
completion. Explicit malformed, null, zero, negative or non-integer values
refuse completion planning before upload or submission; ordinary routes ignore
this unused field.

A completion over that cap returns HTTP 413 with `reason: payload_too_large`,
`limit_kind: workflow_task_completion_bytes` and the actual byte `limit`, before
any workflow state changes. The server discards at most 64 MiB of remaining
upload data for at most two seconds before closing the HTTP/1 connection. This
lets ordinary within-budget uploads finish sending and receive the typed refusal;
clients that exceed either discard bound can still encounter a transport failure.
The [shared size vectors](../resources/platform-protocol-specs/workflow-task-completion-limits-v1-vectors.json)
cover exact and over-cap bodies on both completion routes. Published SDK worker
qualification remains required before claiming this correction delivered.

Native never writes an admitted completion to one database row
([#1234](https://github.com/durable-workflow/server/issues/1234)). The
completion receipt that lets an identical retry replay the original answer keeps
a SHA-256 digest of the request and the created task IDs, not the request body;
each command's arguments are stored in their own rows and are bounded by
`limits.max_payload_bytes`. A completion up to the 32 MiB default cap therefore
records on MariaDB with its 16 MiB default `max_allowed_packet`, as well as on
MySQL, PostgreSQL and SQLite, without raising any database setting. Receipts
written by an earlier native release keep the full request and still replay.

On MySQL and MariaDB, native reads `max_allowed_packet` at startup and logs
`database_packet_limit`, or `database_packet_limit_below_payload_headroom` when
the packet is below four times `DW_MAX_PAYLOAD_BYTES` (8 MiB with the default
2 MiB payload limit). Raise `max_allowed_packet` or lower `DW_MAX_PAYLOAD_BYTES`
when that warning appears: below that headroom a single large argument can
exceed the packet. When the database reports such a refusal (MySQL error 1153
or 1301) for a completion, nothing is recorded and native answers HTTP 413
with `reason: payload_too_large`, `limit_kind: database_max_allowed_packet` and
the packet size as `limit`, which is not retryable. A database that instead
drops the connection mid-statement still surfaces as
`503 storage_unavailable`, so keep the recommended headroom.

### Namespaces
- `GET /api/namespaces` — List namespaces
- `POST /api/namespaces` — Create namespace
- `GET /api/namespaces/{name}` — Get namespace
- `PUT /api/namespaces/{name}` — Update namespace
- `DELETE /api/namespaces/{name}` — Delete namespace and clean up its runtime state
- `PUT /api/namespaces/{name}/external-storage` — Configure external payload storage policy
- `POST /api/namespaces/{name}/retention-plan` — Preview a proposed retention policy without applying it (native Server)
- `POST /api/namespaces/{name}/retention-plan/apply` — Apply a planned retention policy only while the plan still holds (native Server)

New Native remote activities have a one-hour start-to-close deadline when
the caller supplies neither an attempt deadline, a total deadline, nor a
heartbeat timeout. Set `default_activity_start_to_close_timeout_seconds` on
namespace create or update to change the default. A positive integer sets an
override, and an explicit null resets it to 3,600 seconds. The namespace
response reports the effective value. New activity schedules record the
effective policy, and later namespace changes do not alter that policy or
its retries. Set a per-call `schedule_to_start` when an activity also needs
a queue wait deadline.

New Native workflows have no execution or per-run deadline when the client
omits the corresponding timeout and the namespace has no maximum. Configuring
`max_workflow_execution_timeout_seconds` or `max_workflow_run_timeout_seconds`
on the namespace supplies an omitted timeout or clamps a larger request.
Each field accepts a positive integer up to 3,153,600,000 seconds. Set a field
to null to clear it without affecting the other. Start and signal-with-start
receipts include `workflow_timeout_limits` when a maximum applied, including
the requested, maximum, and effective durations and whether the request was
clamped. Later configuration changes do not change existing deadlines or
retained start receipts. New child calls capture their own effective policy
and keep it through child retries. Continue-as-new and redrive keep their
existing inherited deadline behavior. Set explicit timeouts if your application
requires the limits previously supplied by an SDK default.

The native Server uses `DW_HISTORY_RETENTION_DAYS` (1–365 days, default 30)
to seed the initial `default` namespace and when you create a bounded
namespace without a retention period. The stored policy governs each
namespace. Inspect it with `GET /api/namespaces/{name}`. To correct a policy
seeded before this behavior or change it after creation, preview and apply a
retention plan as described below.

#### Retention plan

`PUT /api/namespaces/{name}` activates a new retention policy at once, and the
next retention pass applies it to existing closed runs. To see the impact
first, an admin can send the proposed `retention_mode` and `retention_days` to
`POST /api/namespaces/{name}/retention-plan`. The fields follow the namespace
update's rules, and a field left out keeps its current value. Optional
`scan_limit` (default 1000, at most 10000) bounds each count, and
`hold_scan_limit` (default 100, at most 1000) bounds how many runs are checked
for holds.

```bash
curl -X POST $SERVER/api/namespaces/my-app/retention-plan \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Durable-Workflow-Control-Plane-Version: 2" \
  -d '{"retention_days":7}'
```

The answer has schema `durable-workflow.v2.retention-plan.v1`. It reports:

- `current_policy` and `proposed_policy`, each with its cutoff.
- `policy_revision`, a SHA-256 over the namespace, its stored retention mode
  and days, the days in effect and the namespace's `updated_at`. Any change
  to the retention mode or days produces a new revision. Other namespace
  updates move `updated_at` too, so they usually produce a new revision, but
  only at the stored precision. PostgreSQL and MySQL round `updated_at` to
  the nearest whole second and MariaDB truncates it to the second, so an
  update that stores the same second as the previous namespace write leaves
  the revision unchanged. The server writes SQLite times with milliseconds.
- `plan_revision`, a SHA-256 over `policy_revision` and the proposed mode and
  days. It binds the plan to both the current policy and this exact proposal.
- `retroactive`: `true` when the proposal makes closed runs eligible that the
  current policy keeps (fewer days, or a bounded policy replacing `forever`).
- `changes`: closed, unarchived runs that become eligible for pruning
  (`newly_eligible`), stop being eligible (`no_longer_eligible`), stay
  eligible (`unchanged_eligible`) or stay retained (`unchanged_retained`).
  Each lists up to five example runs, oldest first.
- `exclusions`: archived runs past the proposed cutoff (`archived`), closed
  runs a `forever` proposal keeps (`forever`), open runs (`not_terminal`), and
  eligible runs a prune would currently skip for an open abandoned activity
  (`detached_activity_hold`), a payload reference native cannot settle
  (`external_payload_cleanup_unavailable`) or an active online backup hold
  (`backup_hold`).

Each count carries `count`, `lower_bound` and `complete`. A count that reaches
its bound has `count: null` and `complete: false`, and `incomplete` names it.
Treat such a count as a minimum, not an exact figure.

The plan makes no writes. It changes no policy, marks no row, fetches no
payload object and prunes nothing. It reads one snapshot, so it describes that
moment only. Runs can close, age past the cutoff, be archived or gain and lose
holds, and the policy can change before the next retention pass. It is not a
fixed list of what a later prune will delete.

#### Guarded apply

To apply a planned policy, send the same proposal with the plan's
`policy_revision` and `plan_revision` to
`POST /api/namespaces/{name}/retention-plan/apply`. A retroactive proposal
also needs `"confirm_retroactive_pruning": true`, because pruning is
irreversible. Like the plan, the apply needs an admin.

```bash
curl -X POST $SERVER/api/namespaces/my-app/retention-plan/apply \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Durable-Workflow-Control-Plane-Version: 2" \
  -d '{"retention_days":7,"policy_revision":"sha256:…","plan_revision":"sha256:…","confirm_retroactive_pruning":true}'
```

The checks and the update run in one write transaction, which every namespace
update also takes, so no policy change can land in between. The apply refuses
and changes nothing when:

| Status and reason | Cause |
| --- | --- |
| `409 retention_policy_revision_stale` | The namespace changed after the plan. The answer carries the current `policy_revision`. Request a new plan. |
| `409 retention_plan_revision_mismatch` | The policy sent is not the policy that was planned. Plan this policy first. |
| `422 retention_pruning_confirmation_required` | The proposal is retroactive and `confirm_retroactive_pruning` is not `true`. |
| `422` validation errors, `422 invalid_namespace_definition` | A revision is missing, or the proposal breaks the namespace update's rules. |

An accepted apply answers with schema `durable-workflow.v2.retention-apply.v1`:
`applied_at`, `retroactive`, `confirmed_retroactive_pruning`, the
`previous_policy` with its `previous_policy_revision`, and the applied
`policy` with its new `policy_revision`. A plan that changes the retention
mode or days cannot be applied twice, because applying it changes the
revision. A plan that proposes the current mode and days leaves the policy
unchanged but still moves `updated_at`, which can make other outstanding
plans for the namespace stale. Applying it again is accepted only if the
stored `updated_at` did not change (on PostgreSQL, MySQL and MariaDB, the
same stored second), and then rewrites the same policy. Otherwise it is
refused as stale.

The apply changes only the namespace's policy. It marks, archives and prunes
no run. The policy is active from `applied_at`. Each later retention pass
prunes the closed, unarchived runs past the cutoff as it stands at that pass.
That can include runs that closed or aged after the plan, and it skips runs
archived or held at that time. The plan's counts were a point-in-time scan,
not the set that will be deleted.

`PUT /api/namespaces/{name}` is unchanged. It still activates a policy at once
with no plan or confirmation, so existing clients keep working.

When a namespace enables external payload storage, remote clients upload and
fetch encoded bytes through `/api/external-payloads/v1` using their normal
namespace runtime credential. Workflow, activity, signal, query, update,
schedule, stream, result, and history surfaces carry only codec-tagged opaque
runtime references; backing provider URIs and credentials never cross the HTTP
boundary. The server verifies declared size and SHA-256 before a reference can
be committed to workflow state and verifies backing bytes again before fetch.
History retention and namespace cleanup remain authoritative for backing-object
deletion. See [the runtime external payload transport contract](contracts/external-payload-storage.md)
for the versioned reference shape, discovery fields, limits, expiry, cache, and
typed failure outcomes.

### Workflows
- `GET /api/workflows` — List workflows (with filters)
- `POST /api/workflows` — Start a workflow
- `GET /api/workflows/{id}` — Describe a workflow
- `GET /api/workflows/{id}/runs` — List runs (continue-as-new chain)
- `GET /api/workflows/{id}/runs/{runId}` — Describe a specific run
- `GET /api/workflows/{id}/runs/{runId}/activities` — List a run's activity metadata
- `GET /api/workflows/{id}/debug` — Bounded support diagnostic for the current run
- `GET /api/workflows/{id}/runs/{runId}/debug` — Bounded support diagnostic for a specific run
- `POST /api/workflows/{id}/signal/{name}` — Send a signal
- `POST /api/workflows/{id}/signal-with-start/{name}` — Start or reuse the run and send a signal atomically (native only)
- `POST /api/workflows/{id}/query/{name}` — Execute a query
- `POST /api/workflows/{id}/update/{name}` — Execute an update
- `GET /api/workflows/{id}/updates/{updateId}` — Read an update's status and outcome
- `GET /api/workflows/{id}/runs/{runId}/updates/{updateId}` — Read an update of a specific run
- `POST /api/workflows/{id}/cancel` — Request cancellation
- `POST /api/workflows/{id}/terminate` — Terminate immediately
- `POST /api/workflows/{id}/repair` — Request repair for retryable stuck state
- `POST /api/workflows/{id}/archive` — Archive a closed workflow run

Instance-targeted signal, query, update, cancel, terminate, repair, and archive
routes operate on the current run for the workflow id. Run-targeted command
variants under `/api/workflows/{id}/runs/{runId}/...` are available for
signal, query, update, cancel, terminate, repair, and archive; they only forward
when `{runId}` is the current run and reject historical-run commands with `409`
and `reason: "historical_run_command_rejected"`.

#### Avro JSON signal input

Native Server 3.53.0 and later can accept a signal argument list as an Avro
JSON envelope on `POST /api/workflows/{id}/signal/{name}` only. This option is
off by default. Set `DW_AVRO_JSON_SIGNAL_INPUT_ENABLED=true` to turn it on. The
caller must authenticate as an operator or admin and send a `request_id`.
The server stores the arguments as binary Avro. Each map keeps the order of
its JSON members, so the stored order is the caller's in either encoding;
releases up to 3.56.0 wrote UTF-8 key order
([map order](contracts/avro-json-ingress.md#map-order)). Native Server 3.54.0 and
later advertise the enabled option as `capabilities.avro_json_signal_input_v1`,
`{"supported": true, "version": 1}`, in `GET /api/cluster/info`. With the
option off, or with `DW_AUTH_DRIVER=none`, the member is absent. 3.53.0 does
not advertise the option. Clients send binary Avro when the member is absent. The
[Avro JSON ingress contract](contracts/avro-json-ingress.md) defines the
request, retry and rollout rules.

From Native Server 3.54.0, the run-targeted signal route,
`POST /api/workflows/{id}/runs/{runId}/signal/{name}`, has its own switch,
`DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED`, also off by default, with
the same identity and `request_id` requirements. When it is
on and authentication is enforced, discovery publishes
`capabilities.avro_json_selected_run_signal_input_v1`,
`{"supported": true, "version": 1}`. Each member covers only its own route,
and neither switch turns on the other route. A non-current `{runId}` is still
`409 historical_run_command_rejected`, and the selected run is part of the
`request_id` intent.

Native Server 3.54.0 and later give signal-with-start a third switch,
`DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED`, also off by default. It
admits Avro JSON in `signal_input` only. The start `input` stays binary Avro,
and an Avro JSON start `input` is refused with a `422` validation failure
(`unsupported_payload_codec`) before anything starts. The same identity requirement applies, and
`request_id` is required with an Avro JSON `signal_input`. The intake's
existing key rules decide retries. When the switch is on and authentication is
enforced, discovery publishes
`capabilities.avro_json_signal_with_start_input_v1`,
`{"supported": true, "version": 1}`.

#### Avro JSON update input

From Native Server 3.56.0, `DW_AVRO_JSON_UPDATE_INPUT_ENABLED`, off by
default, admits an Avro JSON `input` envelope on both update routes,
`POST /api/workflows/{id}/update/{name}` and
`POST /api/workflows/{id}/runs/{runId}/update/{name}`. The same identity
requirement as the signal switches applies, and `request_id` is required
with an Avro JSON `input`. Malformed, duplicate-name and repeated-member
input is refused with `422` before anything is written. The server stores
the binary envelope in the caller's map order. The typed intent compares
decoded values, so retries are the same in both encodings and member orders, and the selected run stays part of the intent. When the
switch is on and authentication is enforced, discovery publishes
`capabilities.avro_json_update_input_v1`, `{"supported": true, "version": 1}`.
No signal switch covers the update routes, and this switch covers no signal
route. See the
[Avro JSON ingress contract](contracts/avro-json-ingress.md#update-admission).

#### Avro JSON message-stream input

From Native Server 3.56.0, `DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED`, off
by default, admits an Avro JSON `input` envelope on
`POST /api/workflows/{id}/message-streams/{stream}/messages`. The same
identity requirement as the signal switches applies. The `message_id` keys
the append, so no `request_id` is needed. Malformed, duplicate-name and
repeated-member input is refused with `422` before anything is written. The
server converts to the binary envelope, keeping each map's member order,
before the stream's byte identity. Avro JSON and binary with the same map
order are one message, while the same map in another order, in either
encoding, under the same `message_id` is `409 message_identity_conflict`. When the switch is on and
authentication is enforced, discovery publishes
`capabilities.avro_json_message_stream_input_v1`,
`{"supported": true, "version": 1}`. See the
[Avro JSON ingress contract](contracts/avro-json-ingress.md#message-stream-append-admission).

#### Paged workflow reads

On the native Rust server, `GET /api/workflows/{id}/runs` returns one page of
at most 1,024 runs. `order` is `asc` (oldest first, the default) or `desc`
(newest first). `page_size` (1 to 1,024, default 1,024) sets the page length,
and the response's `next_page_token` (null on the last page, also projected as
`control_plane.next_page_token`) is passed back with the same `order` to read
the next page. `run_count` is the length of the page. `is_current_run` marks
the highest numbered run, on whichever page it appears. A chain longer than
1,024 runs used to be refused with `503`; it is now paged. An out-of-range
`page_size` is refused with `422 invalid_page_size`, an unknown `order` with
`422 invalid_order`, and a token the server did not issue for that order with
`400 invalid_page_token`.

`GET /api/workflows/{id}/runs/{runId}/activities` pages the same way, in the
listing's activity order. `page_size` is 1 to 10,000 with a default of 10,000,
so a request without paging parameters answers as before. The 8 MiB history
budget applies to each page. See
[the activity metadata listing contract](contracts/activity-metadata-listing.md).

`GET /api/workflows` accepts `count=bounded`. The response then carries
`count: {"value", "exact", "limit"}` for every run its filters and visibility
query select, independent of the page. Counting stops at `limit` (10,000).
`exact: false` means at least `limit` runs match and `value` is `limit`. Any
other `count` value is refused with `422 validation_failed`. Without `count`
the response is unchanged.

Describe responses report `actions.can_update: true` only where the update
route would admit an update for some declared name. That is the current run,
when it is pending, running or waiting and has no cancellation fence. Its
workflow contract must also be captured or bound, and must declare at least
one update. Worker availability is not part of the decision; an admitted
update waits for a worker.

`GET /api/workflows/{id}/runs/{runId}/updates/{updateId}` answers like the
instance update read, with the same `wait_for` and `wait_timeout_seconds`
options. An update that belongs to another run of the workflow, or to none,
returns `404 update_not_found` with the requested `run_id`. The route is
authorized like the other workflow reads.

#### Advancing an ordinary retry

When `GET /api/cluster/info` reports `capabilities.targeted_workflow_retry_repair`,
send the scheduled task's `retry_task_id` and a caller-chosen `request_id` to
the workflow repair endpoint. The request advances only that ready ordinary
fault retry on the current active run. Its response reports `repair_dispatched`
when the task became available or `repair_not_needed` when it was no longer
eligible. The command receipt records the action and workers replay the original
workflow history when they claim the retry.

Resend the same request using the same acting principal and run target to read
the original command receipt with `retained: true`. A request ID reused for a
different retry or target returns `409 request_id_conflict`. Use a new request
ID to advance a subsequent retry. Lease recovery and generic repair keep their
existing endpoints and behavior.

#### Recovering a released cancellation turn

For an active run from Native 3.41.0 stuck after a cooperative cancellation
release, send `POST /api/workflows/{id}/runs/{runId}/repair` with an empty JSON
object. This recovery applies when retained history ties the completed turn
writer to one activity stop or child close and the run already has its ready
successor. The repair closes the old turn at the recorded release and
redispatches that same task so it can claim a new turn. The active cancellation
deadline still applies.

#### A run that no worker can replay

A changed workflow can fail to replay the history of a run that started with the
old code, for example because a condition key or a recorded command is different.
The run is then blocked. It stays open and keeps its history, and the Server tries
it again by itself, for as long as it takes. The pause between two tries grows from
a second to at most five minutes.

**What to do:** run a worker that can replay the history, for example by rolling
back the change. That is all. When a new worker process registers on the task
queue, the Server tries the blocked runs of that queue within about a minute.

To see blocked runs, list the workflows with `task_attention=true` or look at
`task_attention` in the run's description:

| Field | Meaning |
| --- | --- |
| `reason` | `workflow_replay_blocked` |
| `message`, `failure_type` | What the worker reported last |
| `blocked_since` | The first of the failed tries in a row |
| `consecutive` | How many tries in a row have failed |
| `next_try_at` | When the Server offers the run again. `null` while a worker has it |
| `workflow_task_id` | The task that is offered again |
| `next_step` | What helps, in one sentence |

`POST /api/workflows/{id}/repair` tries a blocked run now instead of at
`next_try_at`. It changes nothing else, so a run that is repaired without a worker
that can replay it is blocked again after the next try.

Signals and updates that arrive meanwhile are kept. Timers, activities and child
workflows go on, and when one of them ends, the run gets another try at once. A
cancelled run can go on until its cleanup time is over; after that a repair answers
`409 cancellation_deadline_expired`.

#### Signal-with-start

`POST /api/workflows/{id}/signal-with-start/{name}` starts the workflow or
reuses its open run and admits one signal on that run in one transaction
(native Server, advertised as `capabilities.signal_with_start`; published PHP
Server 2.x has no such route). Use it for an entity workflow that must
receive every event even if its run closes between a separate start and
signal. Closed runs, duplicate starts and request keys follow the rules
below.

The body is a start request (`workflow_type`, `task_queue`, `input`,
timeouts, `memo`, `search_attributes`, `business_key`, priority and fairness)
plus three intake fields:

| Field | Meaning |
| --- | --- |
| `signal_input` | The signal's arguments, in the same forms as a signal's `input`. With `DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED`, also an Avro JSON envelope (see [Avro JSON signal input](#avro-json-signal-input)). |
| `request_id` | Optional. The signal's durable command key (see below). |
| `closed_run_policy` | `reject` (default) or `start_new_run`. What a closed current run means. |

`workflow_id` comes from the path; a different body `workflow_id` is a 422.
`duplicate_policy` defaults to `use-existing`.

| Current state of the instance | Result |
| --- | --- |
| No instance | A new run starts under the request's options and the signal joins it. `201`, `start_outcome: "started_new"`. |
| Open run (pending, running or waiting; after continue-as-new, the newest run) | An accepted start command with `start_outcome: "returned_existing_active"` and the signal on that run. `202`. The run's input, history, deadlines and earlier receipts are unchanged. With `duplicate_policy: "fail"` it is refused with `409 instance_already_started`. |
| Closed run, `closed_run_policy: "reject"` | `409 run_not_active` with `run_id` and `run_status`. The closed run is never reopened. |
| Closed run, `closed_run_policy: "start_new_run"` | A fresh run numbered after the closed one starts under this request's input and timeouts, and the signal joins it. `201`, with `closed_run_id`. The closed run keeps its status, history and outcome. |

The response is the signal's receipt (`run_id`, `command_id`,
`command_sequence`, `outcome: "signal_received"`) plus the start's
(`start_command_id`, `start_command_sequence`, `start_outcome`,
`start_command_status`) and `intake_group_id`, which both commands also record
in their command context with `intake.mode: "signal_with_start"`.

The instance's namespace and durable workflow type must match the request,
and so must an explicit `task_queue` when an open run is reused. Every
refusal writes nothing: no run starts, no signal is recorded and no key is
reserved. That covers `workflow_id_reserved_in_namespace`,
`workflow_type_conflict`, `task_queue_conflict`, `instance_already_started`,
`run_not_active`, `task_queue_draining`, and the signal's own `unknown_signal`
(404), `invalid_signal_arguments` (422) and `structural_limit_exceeded`
refusals, which on this route do not leave a rejected signal record. A blank
or whitespace-only signal name is refused with `422 invalid_signal_name`, as on
the signal route.

`request_id` is the signal's command key on the instance. A key binds only
three things: the signal name, the typed signal arguments and the workflow
type (from the retained start command); the intent digest also names the
operation, so a plain signal's key is never a signal-with-start's. A retry
that matches all three returns the original start and signal receipts, with
`retained: true` and the original status code, before any run gate: after
the run closed or continued as new, and even with `start_new_run`, it starts
nothing. The start half is not part of the key: a retry with a different
start `input`, `task_queue`, timeouts, `duplicate_policy` or
`closed_run_policy` also returns the original receipts, unchanged, and the
run keeps the first request's input. This is embedded signal-with-start's
rule for plain intakes, and the PHP, Python and Rust SDKs document it. It
applies to an Avro JSON `signal_input` too, so the digest does not depend on
the encoding ([why](contracts/avro-json-ingress.md#why-the-start-half-stays-outside-the-key)).
A protected intake also binds its start frame. A
different signal name, signal arguments or workflow type, or a key a plain
signal already used, is `409 request_id_conflict` with `conflict` naming the
part (`name`, `arguments`, `workflow_type` or `operation`). Concurrent
retries resolve to one admission, and a key is scoped to its instance: the
same key on another workflow id is an independent intake. Without a key,
each request is its own intake. One admitted intake is one admitted start and
signal; it is not a once-only external effect, so activities the signal
triggers still need their own idempotency.

Signal-with-start rules (registered as native divergence
`signal-with-start-intake`):

- **Closed runs.** When the current run is closed, the Server refuses with
  `409 run_not_active` unless the request sets
  `closed_run_policy: "start_new_run"`, so a closed execution is never
  reopened silently.
- **Duplicate policy.** Besides return-existing-active, the Server accepts
  `duplicate_policy: "fail"`, which refuses an open run with
  `409 instance_already_started` and starts only a new one.
- **Legacy keys.** The Server refuses a key without a recorded
  signal-with-start intent, including a legacy key, with
  `409 request_id_conflict`.

#### Workflow queries

A query is answered by a query-capable worker that replays the run's history.
It never changes the run: no history event, status change or workflow task is
written. The native Server queries any retained run, whatever its status:
pending, running, waiting, completed, failed, cancelled or terminated. A failed
run is where a query helps most with debugging.
The query binds the run it was admitted for, through the same route, lease and
deadline fences as an open run, so the worker receives that run's id, status
and complete history up to its terminal event. Published PHP Server 2.x
refuses failed, cancelled and terminated runs with `409 run_not_active` and
queries completed runs only. Describe reports `actions.can_query: true` on the
current run when its history is retained and a compatible query worker is
registered.

A run whose history is no longer available cannot be replayed, so it is
refused instead of being queried against an empty history. That covers runs
whose details retention pruned (`history_state: "pruned"`) and runs whose
`WorkflowStarted` event is missing (`history_state: "missing"`).

A query answer carries the value in `result` and its Avro frame in
`result_envelope`. A worker that sends a plain JSON `result` beside the
envelope, as the PHP, Python and Rust SDKs do, gets that `result` returned as
sent. A worker that sends only `result_envelope`, as the Go SDK does, gets the
envelope projected into `result` with the run description's preview rules:
int64 values stay exact JSON integers, and bytes become
`{"$type":"bytes","base64":"…"}`. A protected frame becomes
`{"$type":"protected","version":1}` and is never opened. `result` stays `null`
for an external payload reference, a frame that does not decode, or a blob or
projection larger than the 256 KiB query result budget. Read `result_envelope`
in those cases. A completed update's `result` is projected the same way on the
update route, `GET /api/workflows/{id}/updates/{updateId}` and
`GET /api/workflows/{id}/runs/{runId}/updates/{updateId}`. `result_envelope`
is always returned unchanged and remains the authoritative value. Before
3.52.0, these query answers and every update response had `result: null`.

Every query failure has the query response shape (`workflow_id`, `run_id`,
`target_scope`, `query_name`, `result: null`, `reason`, `message`, and the
`control_plane` envelope). The reasons:

| Status | `reason` | Meaning for the caller |
| --- | --- | --- |
| 404 | `instance_not_found` | The workflow does not exist in this namespace. |
| 409 | `historical_run_command_rejected` | A run-targeted query named a run that is not the current run. Query the current run. |
| 409 | `query_history_unavailable` | The run's history was pruned or is missing; `history_state`, `run_status` and `is_terminal` say which run. Retrying cannot succeed. Use a retained export or archive instead. |
| 422 | `validation_failed` | `input` is not an array. |
| 404 | `rejected_unknown_query` | The run's recorded contract, or the worker, does not declare this query name. |
| 422 | `invalid_query_arguments` | The arguments do not match the declared query contract; `validation_errors` lists each problem. |
| 409 | `query_worker_unavailable` | No active worker on the task queue accepts query tasks. The request first waits up to `DW_QUERY_TASK_TIMEOUT` for one to register. Start or register a query-capable worker. |
| 409 | `query_worker_incompatible` | Query-capable workers exist, but none advertise the workflow type, the run's build compatibility or its recorded definition fingerprint. Refused at once. Deploy a compatible worker. |
| 429 | `query_task_queue_full` | The task queue already holds `DW_QUERY_TASK_MAX_PENDING_PER_QUEUE` pending queries. Retry later. |
| 413 | `query_snapshot_exceeds_budget` | The run's history is larger than one query snapshot. |
| 409 | worker-supplied, default `query_rejected` | The worker failed the query; `message` carries its explanation. |
| 504 | `query_task_not_claimed` | No compatible worker claimed the query before its deadline, for example because every worker was busy. If the route disappeared meanwhile, the route's 409 reason is returned instead. Safe to retry. |
| 504 | `query_worker_execution_timeout` | A worker claimed the query but did not answer before the deadline, for example during a long replay. The message names the worker. Retry, or raise `DW_QUERY_TASK_TIMEOUT` for runs with long histories. |
| 504 | `query_worker_timeout` | The query ended in another state without an answer before the deadline; the message names the last task status. Safe to retry. |
| 409 | `query_task_timed_out` | The query task's record expired before its answer was read. Submit the query again. |

The query deadline is `DW_QUERY_TASK_TIMEOUT`: by default
`min(max(DW_WORKER_POLL_TIMEOUT + 15, 40), 55)` seconds, so 45 seconds with the
default 30-second worker poll. A worker's lease on a query task is
`DW_QUERY_TASK_LEASE_TIMEOUT` and never extends that deadline. A timed-out
query is not resumed; submit it again as a new query.

A signal or update `request_id` is a durable command key on the workflow
instance (native Server 3.9.0 and later, advertised as
`capabilities.command_request_keys`). The first accepted signal or update under
a key is the only command it admits:

- A retry with the same command intent returns the original receipt, including
  its `command_id`, `run_id` and, for an update, `update_id`. It writes nothing.
  The intent is Core's CommandIntent v1 digest over the command type, name,
  typed arguments and explicit run target, so `1`, `1.0` and `"1"` differ and
  map key order does not matter. The receipt is found before any run gate, so a
  retry after the run closed or continued as new still gets it. A retained
  receipt carries `retained: true` and `intent_verified: true`.
- The same key with a different name, arguments or run target is refused with
  `409`, `reason: "request_id_conflict"` and `outcome:
  "rejected_request_id_conflict"`. The response names the part that differs in
  `conflict` and the original command in `retained_command_id`. Nothing is
  written, and the key keeps its original receipt. Clients and SDKs must not
  retry this 409 unchanged: it means the key was reused for different input.
  Send the original input to recover the receipt, or use a new key.
- A refused signal (for example `run_not_active` or `unknown_signal`) does not
  reserve its key; retrying it is evaluated again.
- The key is stored hashed and the intent as its digest, never the arguments.
  Both live as long as the command does. When retention prunes a run's details,
  its commands' keys and digests go with them, and a later request under that
  key is a new command.
- A receipt written before intent digests were introduced has no recorded
  intent. An exact raw-key retry reads back the original command only when
  the name matches and any explicit run target is the original run. It carries
  `retained: true` and `intent_verified: false`. Arguments are not compared;
  the readback does not establish that the retry's input equals the original.
- An ambiguous raw-key or hashed-key match is refused with
  `409 request_id_ambiguous`, `intent_verified: false` and `retryable: false`,
  without selecting a receipt or writing anything. This includes a legacy
  raw key that looks like another key's hash token and database collation
  collisions. Inspect the original command before using a new key; do not
  retry an ambiguous key automatically.

Before 3.9.0, a repeated signal `request_id` recorded a second signal, and an
update retried with changed arguments returned the original receipt.

For this Server API, the body `request_id` is the caller key. `X-Request-Id`
and `X-Correlation-Id` are audit correlation only. Omitting the body key admits
an independent operation, even if a proxy reuses its header. Caller keys are
opaque and case-sensitive, including the literal string `0`, up to the existing
255-character validation limit. The command context and `requestId()` accessor
retain that logical key; the indexed database column uses an internal bounded
lookup token. Historical body keys remain readable without rewriting old rows.

Drain and restart all direct database writers together when upgrading to the
new token format. After new updates are admitted, an older writer is not a safe
rollback target. Remote SDK clients need no change for this key correction.

Keep one key for retries of the same logical operation and use a new key for a
new operation. `wait_for: "accepted"` confirms admission, while `wait_for:
"completed"` requests the retained completion result. The PHP Server 2.x line
does not compare arguments for a reused update key and does not deduplicate
signals.

A completion wait holds the request open, so the server bounds it. An update's
`wait_timeout_seconds` must be an integer from 1 to 60, on the update route and
on bridge `update_workflow` targets. A larger value is refused with HTTP 422
(`validation_failed`) before the update is admitted, and nothing is recorded.
When the field is absent, the wait lasts
`DW_V2_UPDATE_WAIT_COMPLETION_TIMEOUT_SECONDS`, which is also capped at 60. If the update is still
incomplete when the wait ends, the response reports `wait_timed_out: true`;
the update itself continues, and its status can be read later. The control-plane
request contract publishes the bound as
`operations.update.fields.wait_timeout_seconds.maximum`
([#775](https://github.com/durable-workflow/server/issues/775)).

Workflow starts fail closed with `409` / `reason: "task_queue_draining"`
when the requested task queue has been explicitly drained and no active worker
cohort remains to claim new work. The response includes
`routing_status`, worker counts, and `draining_build_ids` so operators can
distinguish "wait for the active cohort to return" from "resume or replace the
drained build cohort first."

Workflow debug responses are capped support snapshots, not full run exports:
the server fetches at most 25 pending workflow tasks, 25 pending activities
with only each activity's current/latest attempt, and 10 recent failures. The
last history event includes only sequence, type, timestamp, and bounded payload
metadata by default; add `include_last_event_payload=true` to include at most a
4 KiB JSON preview. Use the history endpoints when a full replay/debug archive
is needed.

Each recent failure includes a `supporting_event` reference. A retained reference
contains the failure event's sequence, type, timestamp and an opaque
`next_page_token`. Pass that token unchanged to the selected run's history
endpoint to load a page starting at the event. A missing reference reports
`pruned` when run details were reclaimed, or `unavailable` otherwise.
`recent_failures_truncated` indicates that more than ten failure records exist.
These references load event metadata without decoding the complete run history.

For a ready workflow task, debug findings also explain delivery eligibility.
`workflow_build_draining` identifies the required drained build and queue.
Resume that build and start or restart a compatible workflow worker. Resume
permits delivery but does not restart an exited process.
`no_eligible_workflow_worker` means the task is ready but no active worker with
a live matching compatibility heartbeat advertises its build and workflow type
on that queue. Start a matching worker and let it register and poll. Keep the
existing run, build pin and recorded history. Each finding includes
`routing_status`, `required_build_id`, `task_queue`, `next_event` and
`expected_resolution`. Protocol compatibility fields continue to describe code
support. Work not yet due, an ordinary wait without a ready task and terminal
runs do not produce these routing findings.

The candidate cooperative-cancellation runtime adds `cancellation_cascade_supported`
and `cancellation_cascade` to both debug responses. A supported runtime returns
`null` when the selected run has no cooperative request. An older installed
runtime reports support as `false`. This read-only view does not require worker
protocol 1.20 to inspect already recorded evidence.

The `durable-workflow.cancellation-cascade/v1` view joins the original root
request, its immutable cleanup deadline, each visible run's local request and
lifecycle, child propagation, activity fencing and matching stop receipts,
cleanup lease recovery, and the recorded terminal cleanup outcome. Selecting a
historical run keeps that run selected. Every related run is checked against
the namespace before its identity or history is returned. Activity fencing
alone does not prove that its callback stopped. Recovery records identify the
old and replacement grants without guessing why a worker lost its lease.

The view inspects at most 20 runs, 100 relationship edges, 128 recent relevant
history events per run and 512 recent history events in total. Original request
events are loaded separately so clipping recent history does not change the
root budget. Each request text field is capped at 8192 bytes. Missing,
inaccessible, inconsistent or clipped evidence is explained in `findings` and
sets `inspection_complete` to `false`. `inspection_complete` describes the
evidence inventory, not whether cleanup succeeded. Use the history endpoints
for evidence outside these bounds. This candidate contract is not a claim
about the currently published Server image.

### Standalone Activities

A standalone activity is an activity a client starts directly, outside any
workflow. Workers poll and complete it like any other activity task; the
server records it in its own host run of workflow type
`dw.standalone_activity`, which has no workflow task and closes with the
activity's outcome.

- `POST /api/activities` — Start a standalone activity
- `GET /api/activities` — List standalone activities (`status` = `running`,
  `completed` or `failed`; `page_size` 1–200, default 50; `next_page_token`)
- `GET /api/activities/{activity_id}` — Describe the current run of an activity

```bash
curl -X POST $SERVER/api/activities \
  -H "Authorization: Bearer $OPERATOR_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Namespace: default" \
  -H "X-Durable-Workflow-Control-Plane-Version: 2" \
  -d '{
    "activity_id": "invoice-42",
    "activity_type": "billing.send_invoice",
    "task_queue": "billing",
    "input": ["invoice-42"],
    "duplicate_policy": "use-existing",
    "retry_policy": {"max_attempts": 3, "backoff_seconds": [5, 30]},
    "start_to_close_timeout_seconds": 60
  }'
```

**Start fields.** `activity_type` is required (at most 255 characters).
`activity_id` is optional: up to 128 letters, digits, `.`, `_`, `:` or `-`;
the server generates one when it is omitted. `task_queue` defaults to
`default`. `activity_class` is a free-form label for describe and list.
`input` is [plain JSON](#json-input) or a payload envelope. `business_key`,
`retry_policy` (`max_attempts`, `backoff_seconds`,
`non_retryable_error_types`) and the timeouts
`start_to_close_timeout_seconds`, `schedule_to_start_timeout_seconds`,
`schedule_to_close_timeout_seconds` and `heartbeat_timeout_seconds` have
their in-workflow meaning. Without a retry policy an activity is
[tried until it succeeds](#activity-attempts).

A new run answers `201` with `activity_id`, `activity_execution_id`, the host
`workflow_id` and `workflow_run_id`, `status: "running"`, the deadlines,
`outcome: "started_new"` and `command_status: "accepted"`.

**Duplicate starts and id reuse.** `duplicate_policy` has workflow start's
values (native Server; published PHP has no policy and answers a running id
with a `422` validation error on `activity_id`):

| Policy | The id's current run is still running | The id's current run is closed |
| --- | --- | --- |
| `fail` (default) | `409`, `reason: "activity_already_started"`, `outcome: "rejected_duplicate"`, naming the running `activity_id` and `workflow_run_id`. | A new run starts (`201`). |
| `use-existing` | `200` with the running activity in the start response's shape and `outcome: "returned_existing_active"`. | A new run starts (`201`). |

Neither duplicate answer writes anything, and `use-existing` does not compare
the request with the original start: it returns the activity already running
under that id, whatever its type or input. A client that retries a start
after a lost response should send `use-existing` with the same
`activity_id`. Both answers come before the queue's drain check, so a retry
still finds its activity on a queue that has since begun draining. A closed
id always starts a new run, numbered after the previous ones; use a new id
when a repeat must not run again. An id already used by a workflow cannot be
used for a standalone activity (`422` on `activity_id`), and an id reserved
in another namespace is `409 activity_id_reserved_in_namespace`.

**Waiting, describing and cancelling.** `GET /api/activities/{activity_id}`
describes the id's current run: `status` (the host run's status),
`activity_status`, `closed_reason`, the deadlines, `attempt_count`,
`current_attempt` and every attempt, and `result` once the activity
completed. To wait for an outcome, poll it until `status` is no longer
`running`; a terminal failure or timeout fails the host run with the
activity's failure. The host run is an ordinary run under the same id, so
`POST /api/workflows/{activity_id}/cancel` or `/terminate` stops it and
`GET /api/workflows/{activity_id}/runs/{workflow_run_id}/history` shows its
history. An unknown id, or an id that names a workflow, is
`404 activity_not_found`.

**Limits, storage and retention.** The request body is bounded by
`DW_MAX_PAYLOAD_BYTES` (2 MiB by default; `413 payload_too_large`). Large
input follows the namespace's [external payload storage](#external-payload-storage)
policy: a reference envelope is stored as given, and external storage
refusals use the typed external payload outcomes (for example
`external_payload_unavailable`, 503). [Storage admission](storage-admission.md)
refuses starts unless storage is in its normal state, and a task queue whose workers
are all draining refuses new starts with `409 task_queue_draining`. Closed
host runs are kept and pruned by the namespace's history retention like
workflow runs.

### History
- `GET /api/workflows/{id}/runs/{runId}/history` — Get event history
- `GET /api/workflows/{id}/runs/{runId}/history/export` — Export replay bundle

### External Payload Storage
- `POST /api/storage/test` — Round-trip diagnostic for the selected namespace storage policy

The storage diagnostic writes, reads, verifies, and deletes small and large test
payloads through the namespace's configured policy. The Server stores
external payloads only with the `local` driver. The diagnostic answers
`storage_driver_unavailable` when the request names a driver other than the
namespace's, or when the namespace's policy names a driver other than `local`.
See the
[external-payload backing-storage setup](contracts/external-payload-storage.md#self-hosted-backing-storage)
for the directory a multi-node deployment shares.

Storage failures on the `local` driver are classified
([#589](https://github.com/durable-workflow/server/issues/589)). Each reason
below is returned on the payload transport upload and fetch, on workflow
start, on worker task completion, and by the storage diagnostic. None of them
includes the storage location or the storage's own error text.

| Reason | Status | Retryable | Meaning and fix |
| --- | --- | --- | --- |
| `external_payload_storage_access_denied` | 424 | no | The storage refused the server's identity: the local directory or object is not readable or writable by the server's user (EACCES/EPERM). Give the server's user read and write access to the namespace's storage root and everything under it, then retry. Retrying earlier will not succeed. |
| `external_payload_unavailable` | 503 | yes | Any other storage failure: a missing or unmounted root, a path that is not a directory, a full disk, an I/O error. Restore the storage, then retry. |
| `external_payload_not_found` | 404 | no | The referenced object is gone from the storage. |

A failed native storage diagnostic answers with the same status and also
names the step: `operation` is `put`, `get` or `delete`, and `payload` is
`small_payload` or `large_payload`. When the read fails after a successful
write, the diagnostic still deletes the object it wrote, once, and reports
that in `cleanup` (`{"operation":"delete","outcome":"deleted"}` or
`"failed"`) without replacing the read failure. `cleanup` is null otherwise.

A service call's request payload can be stored by reference
(`{codec, external_payload}`) on the native server
([#1746](https://github.com/durable-workflow/server/issues/1746)). The
reference is read only in the caller's namespace. A started workflow or a
scheduled activity holds a copy registered in the target namespace's storage,
under its binding and quota and with the same codec, size and SHA-256, when
the target's policy keeps a value of that size by reference. Otherwise, and
for a signal, update, query or invocable carrier, the handler takes the bytes
inline, within `DW_MAX_PAYLOAD_BYTES`. A carrier is never sent a reference or
a storage location. A copy that no call claims expires as an abandoned
upload. What cannot be read or carried fails the call with a typed
`external_request_payload_*` failure, listed in
[the Nexus contract](contracts/nexus.md).

Every non-health, non-discovery control-plane endpoint must send
`X-Durable-Workflow-Control-Plane-Version: 2` on the request. That
covers namespace, schedule, search-attribute, task-queue, worker-management,
system, workflow, and history endpoints. Requests without that header or
with legacy `wait_policy` fields are rejected. Mutating requests with bodies
must use `Content-Type: application/json` or another `application/*+json` media
type; XML, form, and other body formats return a versioned 415 response before
controller work. Workflow and history responses always return the same header.
The v2 canonical workflow command fields are
`workflow_id`, `command_status`, `outcome`, plus `signal_name`, `query_name`,
or `update_name` where applicable and, for updates, `wait_for`,
`wait_timed_out`, and `wait_timeout_seconds`.
Validation failures return HTTP 422 with `reason: validation_failed` plus both
`errors` and `validation_errors`; workflow operation routes also project that
reason and validation detail into the nested `control_plane` metadata. Current
run-targeted command routes project the URL `run_id` in the response and
`control_plane.run_id` so clients can distinguish instance-level commands from
explicit selected-run commands.

Only `GET /api/health`, `GET /api/ready`, and `GET /api/cluster/info` are
exempt. They are intentionally version-free so probes can check liveness and
readiness, and clients can discover the supported control-plane version before
adopting it.

Workflow control-plane responses, including run-history listing responses, also
publish a nested, independently versioned `control_plane.contract` boundary
with:
- `schema: durable-workflow.v2.control-plane-response.contract`
- `version: 1`
- `legacy_field_policy: reject_non_canonical`
- `legacy_fields`, `required_fields`, and `success_fields`

Clients can validate that nested contract separately from the outer
`control_plane` envelope.

On both the PHP and native servers, `wait_new_event=1` on the run history
endpoint waits for a committed event after `next_page_token`. If the page
already has events, the server returns it immediately. If the configured
`DW_WORKER_POLL_TIMEOUT` expires first, the server returns an empty page.
Use `wait_new_event=0` or omit the flag for an immediate read.

A run whose details history retention pruned has no events left. Its history
endpoint answers `200` with `events: []` and `next_page_token: null` for the
first page and for any later token, including one issued before the prune.
`wait_new_event=1` returns that page at once. The native server also reports
`history_complete: false` and `details_state: "pruned"` on that page, as the
run's history export does. Published PHP Server answers the same empty, final
page without those two fields, after waiting out `wait_new_event=1`. A retained
run's page has neither field. Use a history archive taken before the prune to
read the pruned events. The `413 history_event_exceeds_page_budget` refusal is
reserved for a retained event larger than one history page.

History export responses are the exception inside the workflow route group:
`GET /api/workflows/{id}/runs/{runId}/history/export` returns the replay bundle
as-is so its integrity checksum and optional signature cover the exact artifact
the client receives.
On the native Rust server, add `download=1` (or `download=true`) to receive the
same bytes with
`Content-Disposition: attachment; filename="{id}-{runId}-history.json"` and an
RFC 8187 `filename*` for names outside printable ASCII. `download=0`, `false`
or no value keeps the plain response. Other values are refused with
`422 invalid_download`.
A run whose activity failure history retains a cause chain is exported only in
the portable history envelope, requested with
`schema=durable-workflow.portable.history-export&schema_version=1`. A bundle
request for that run is refused with `409 history_export_portable_envelope_required`.
`POST /api/workflows/import/history` accepts the envelope only when activity
failure cause admission is enabled. See
[Remote activity failure causes](contracts/activity-failure-cause-chain.md#native-export-and-import).
The bundle keeps each external payload as a reference envelope and copies no
bytes. For an archive that outlives retention cleanup and the payload store,
copy the referenced objects under the backup hold into a
[self-contained verified history archive](history-archives.md).

The server also publishes the current request contract in
`GET /api/cluster/info` under `control_plane.request_contract` with:
- `schema: durable-workflow.v2.control-plane-request.contract`
- `version: 1`
- `operations`

Treat that versioned manifest as the source of truth for canonical request
values, rejected aliases, and removed fields such as start
`duplicate_policy` and update `wait_for`. Clients should reject missing or
unknown request-contract schema or version instead of silently guessing.

`GET /api/cluster/info` also includes `client_compatibility`, whose
`authority` is `protocol_manifests`. The top-level server `version` is build
identity only; CLI and SDK compatibility must be decided from
`control_plane.version`, `control_plane.request_contract`, and, for workers,
`worker_protocol.version`. Unknown, missing, or undiscoverable protocol
manifests should fail closed.

The same cluster-info response publishes `skew_refusal_matrix_contract`, a
machine-readable matrix for published-artifact compatibility checks. It names
the required CLI, Python SDK, PHP worker, and Waterline pairings, the compatible
and intentionally skewed version classes, the allowed worker and Waterline
classifications, and the wire evidence a conformance run must capture before a
skew result can pass. Smoke-only compatibility evidence is explicitly
non-passing under that contract. The manifest also publishes the host-runner
handoff for the full matrix, including focused coverage-gap findings for any
unexecuted cell.

### Worker Protocol

An ordinary workflow-task fault leaves the run open and schedules another
attempt of that logical task. The delay starts at one second, doubles with
each consecutive accepted fault, and includes up to 255 milliseconds of
stable per-run jitter, capped at 60 seconds. A task created after successful
progress begins with a fresh count. Run describe exposes the selected pending
retry in `workflow_task_retry`. That view and run diagnostics show its
`consecutive_fault_count` and `available_at`. The retry is the same task with a
higher attempt number. If the worker can't replay the run's history, the pause
grows up to five minutes, see
[A run that no worker can replay](#a-run-that-no-worker-can-replay). A
waiting-for-history acknowledgement isn't a fault.

A continue-as-new refused as `promoted_build_unavailable` and reported with
that failure reason backs off on the same schedule. An accepted build-id or
deployment action that leaves its task queue with a selected build (promote,
resume, drain or rollback) makes every such waiting retry in the namespace
available at once, so a promotion doesn't wait out the backoff. A retry that
is refused again backs off for longer.
- `POST /api/worker/register` — Register a worker
- `DELETE /api/worker/registrations/{workerId}` — Legacy worker self-deregistration
- `POST /api/worker/registrations/{workerId}/deregister` — Fenced worker self-deregistration when advertised by the server. See [the retry and authority contract](worker-deregistration-contract.md).
- `POST /api/worker/heartbeat` — Worker fleet heartbeat (free task slots, basic process metrics)
- `POST /api/worker/workflow-tasks/poll` — Long-poll for workflow tasks
- `POST /api/worker/workflow-tasks/{id}/heartbeat` — Workflow task heartbeat
- `POST /api/worker/workflow-tasks/{id}/complete` — Complete workflow task
- `POST /api/worker/workflow-tasks/{id}/fail` — Fail workflow task
- `POST /api/worker/activity-tasks/poll` — Long-poll for activity tasks
- `POST /api/worker/activity-tasks/{id}/complete` — Complete activity task
- `POST /api/worker/activity-tasks/{id}/fail` — Fail activity task
- `POST /api/worker/activity-tasks/{id}/heartbeat` — Activity heartbeat

Native Server accepts condition waits as members of an `all` group. Each
condition resolves when its predicate succeeds or its timeout expires. A
signal can reevaluate an open condition and reopen it at the same group
position if its predicate is still false. The barrier releases after all
members have resolved.

Native Server returns `grouped_condition_waits` version 1 at registration to
workers that declare `grouped_condition_wait_replay`. Upgrade every worker
that can receive tasks for these workflows before authoring them. The
registration capability does not restrict task delivery to those workers.

Worker-fleet heartbeats accept optional `task_slots` (`workflow_available`,
`activity_available`, `session_available`) and `process_metrics`
(`cpu_percent`, `memory_bytes`, `process_uptime_seconds`, `process_id`,
`host`, `process_started_at`) so operators can answer "what workers are
polling task queue X right now, what's their slot capacity, when did each last
check in" via `GET /api/workers`, the CLI `dw worker:list` /
`dw worker:describe`, and the Waterline Worker Status view.
`process_started_at` is a process identity value, alongside `host` and
`process_id`, that lets the server distinguish a restarted process that reused
the same worker id and OS pid. The register and heartbeat acknowledgements
advertise the recommended cadence in `heartbeat_interval_seconds` (default
10s, configurable via `DW_WORKER_HEARTBEAT_INTERVAL_SECONDS`); workers that
miss enough heartbeats fall out of the default `GET /api/workers` and
`dw worker:list` active roster after `DW_WORKER_STALE_AFTER_SECONDS`; operators
can still ask for the expired diagnostic set with `status=stale`, and stale
workers stop being considered for query-task dispatch and routing-gate
admission.

Native advertises `query_task_slot_reporting` in cluster discovery and the
registration receipt. A query worker can declare `max_concurrent_query_tasks`
at registration and report `task_slots.query_available` in heartbeats. The
worker management endpoints show query capacity and availability for those
registrations. Omission keeps the previous observation, and an explicit null
clears it. Use these counts for worker diagnostics.

On the native Rust server, `GET /api/workers` returns one page of at most 100
registrations in worker id order. `page_size` (1 to 100, default 100) sets the
page length, and the response's `next_page_token` (null on the last page) is
passed back as `next_page_token` to read the next page. The status filter is
applied before the page is cut. An out-of-range `page_size` is refused with
`422 invalid_page_size`, and a token the server did not issue with
`400 invalid_page_token`. The response also reports
`registration_retention_seconds`.

A lease's owner and attempt number are visible to other workers in the
namespace, so they do not prove that a request comes from the lease holder.
A worker that declares the `lease_registration_token` capability when it
registers sends the `registration_token` that registration returned with
every lease request: workflow-task complete, fail, heartbeat and history;
activity complete, fail, heartbeat, renew-lease, acknowledge-cancellation,
continuation history and continuation complete; cancellation scopes and
deliver-cancellation; the prepared local-activity routes (prepare, recover,
checkpoint, checkpoint-group, and each attempt's control, heartbeat, outcome
and acknowledge-cancellation); query complete and fail; and update-validation
approve and reject. A missing or stale token is refused with
`409 lease_credential_mismatch`, and such a worker deregisters itself only
through `POST /api/worker/registrations/{worker_id}/deregister`. Its fleet
heartbeat (`POST /api/worker/heartbeat`) carries the same token, so no other
caller can keep a stopped worker listed as active. Worker-session create,
heartbeat and close carry it too; a session request without it is refused with
`409 stale_worker_registration`. An activity continuation completes its
workflow task with the token the activity request carried. An administrator
can still remove any worker with `DELETE /api/workers/{workerId}`, which needs
no worker's token.
This proof applies to every worker by default. Workers need the PHP SDK 3.49.0,
the Python SDK 2.42.0 or the Rust SDK 5.11.1, or later. An older one is refused when it
registers, with `409 worker_sdk_too_old` and the version it needs. Programs that only
start workflows or ask about them can use older versions.
`DW_WORKER_LEASE_CREDENTIAL=declared` is an explicit, temporary
compatibility opt-down that requires the token only from declaring workers;
non-declaring workers retain the cross-worker authorization exposure while it
is selected.

Registering again rotates the token and takes back the replaced registration's
leases, except on activity attempts that had started. Those keep their lease,
and accept the token that claimed them as well as the new one. Registration
itself needs only a worker credential for the namespace, so a caller holding
one can replace a registration with the same worker ID. That returns the
replaced worker's workflow tasks to their queue, and lets the caller act as
that worker from then on, including on its running activities. Give
each deployment its own namespace or runtime credential where workers must not
be able to interrupt one another. Registration, fenced deregistration and every lease request are
serialized transitions: the token is read in the same transaction that
changes the lease, under the store-wide transition lock (`BEGIN IMMEDIATE` on
SQLite, a PostgreSQL transaction advisory lock, and a `FOR UPDATE` read of the
schema row on MySQL and MariaDB). A request therefore commits either before a
rotation, with the token that was current, or after it, when its old token
matches nothing but the activity attempts it claimed.

The native server deletes a registration that has had no heartbeat for
`DW_WORKER_REGISTRATION_RETENTION_SECONDS` (default 86400, 24 hours; never
less than the stale window). A worker that crashed, was OOM-killed or
SIGKILLed, or stopped without deregistering is listed as `stale` until then,
and is removed afterwards by the maintenance loop or by a later worker
registration in its namespace. Active and draining workers heartbeat and are
never removed, nor is a silent registration that still holds an unexpired
task lease. Removal retires the registration like deregistration; the
worker's runs, pinned build ids, rollouts and pending tasks stay, so
`GET /api/task-queues/{name}/build-ids` still reports a pinned build with
pending tasks as `no_compatible_worker` after its last worker is removed.

**To take work away from a worker**, choose by what you want:

| You want | Do this |
| --- | --- |
| To stop one worker | Stop its process, for example with `SIGTERM`. The SDKs then deregister the worker. |
| To replace the workers of a build | [Start the new ones, promote them, and retire the old build](https://durable-workflow.com/docs/polyglot/worker-build-id-rollout/) |
| To stop a bad build at once | `dw task-queue:drain QUEUE --build-id=BUILD`. Its workers get no new tasks. Its open runs wait until `dw task-queue:resume`, and no other build takes them over. |
| To remove a dead worker from the list | `DELETE /api/workers/{workerId}` with an admin token, or `dw worker:deregister` |

Deleting only removes the Server's record. It doesn't stop the process, and
the tasks that the worker holds go to other workers. A worker that still runs
gets `worker_not_registered` on its next request. Depending on its SDK version,
it registers again and goes on, or it ends.

The current server advertises worker protocol `1.20` by default. Worker-plane
requests should send the highest `X-Durable-Workflow-Protocol-Version` their SDK
implements, and worker-plane responses always echo the server's advertised
version in the same header plus the `protocol_version` body field.
Worker-protocol compatibility is same-major with a worker minor less than or
equal to the server minor: a server advertising `1.20` accepts worker requests
for `1.0` through `1.20`, including older `1.19` and `1.17` workers. Requests
with a missing, malformed, different-major, or higher-minor protocol version are
rejected with `missing_protocol_version` or `unsupported_protocol_version` and a
`supported_version` value that tells the worker what the server advertises.
Worker-session routes and `worker_session` workflow commands additionally
require request protocol `1.8` or newer; older same-major workers remain
accepted for non-session work and receive `worker_sessions_unavailable` if they
try to use session features.
Worker requests with bodies follow the same JSON media-type requirement as the
control plane and return a worker-protocol 415 response for XML, form, or other
non-JSON body formats.
Worker registration, poll, heartbeat, complete, and fail responses all include
`server_capabilities.supported_workflow_task_commands` so SDK workers can
negotiate whether the server only supports terminal workflow-task commands or
the expanded non-terminal command set. The same `server_capabilities` object
also advertises command-option support for activity retry policies, activity
timeouts, child workflow retry policies, child workflow timeouts, parent-close
policy, and non-retryable failures. SDK workers can therefore negotiate worker
behavior from either `GET /api/cluster/info` or any worker-plane response.
Native advertises `workflow_cancellation_turn_release` when cooperative
cancellation closes a tracked workflow turn as it releases the claim to wait
for a child close or activity stop. Go workflow workers require that capability
in discovery and their registration receipt before accepting cooperative
cancellation. A Go worker that also serves activities requires
`activity_cancellation_acknowledgement` on both responses.
Memo upserts and explicit typed search-attribute updates additionally require
the matching registered worker capability. Durable condition-wait occurrence
identity requires protocol `1.17`; older workers remain eligible for workflows
whose replay history does not contain that identity.
Native additionally advertises `condition_wait_idempotent_reopen` when opening
an already-unresolved occurrence preserves its existing wait and deadline.
See [idempotent condition-wait opens](contracts/condition-wait-occurrences.md).
Native advertises `activity_workflow_continuation` for activity completions
that also complete the run's resumed workflow task with worker-computed
commands. Its top-level fields describe version 1 and keep `version: 1` for
released SDKs; `supported_versions` lists `[1, 2]` and the `v2` member names
the version-2 endpoint, commands, required worker capabilities
(`sticky_execution` and `sticky_history_suffix`) and the history tail budgets
(`tail_max_events`, `tail_max_bytes`). Continuations are opt-in per request and
default-off in the SDKs. See
[activity workflow continuation v2](contracts/activity-workflow-continuation-v2.md).

History events never change once recorded. A worker's history adds one member
to a recorded event: `workflow_sequence` on `SignalReceived`, after the signal
has been applied. It is the sequence of the wait that consumed the signal. An
SDK that compares a retained event with a fresh read must accept that one
addition. The run's history route and the history export show the event as
recorded. See
[the late `workflow_sequence` on a worker's `SignalReceived`](contracts/signal-received-late-sequence.md).

Long-poll wake-ups use short-lived cache-backed signal keys plus periodic
reprobes. Multi-node deployments therefore need a shared cache backend for
prompt wake behavior; without one, correctness still comes from the periodic
database recheck, but wake latency will regress toward the forced recheck
interval.

Server-owned cache keys and metric label sets are governed by the bounded-growth
policy in `config/dw-bounded-growth.php`; the human-readable inventory lives in
`docs/bounded-growth.md`.

The Server runs only as a standalone HTTP process, so cluster discovery
publishes no `topology` manifest.
`DW_SERVER_TOPOLOGY_SHAPE=embedded` or `split_control_execution`, and
`DW_SERVER_PROCESS_CLASS=scheduler_node` or `worker_node`, refuse startup (see
the configuration audit table below). PHP Server 2.x published a `topology`
manifest with a role vocabulary, process-class assignments and a matching-role
block, gated routes with `topology_role_unavailable`, and added a topology
summary to `/api/health` and `/api/ready`. The native Server has none of these.

Those runtime-serving write and poll routes also fail closed on bootstrap
blockers. If database connectivity or workflow-table migrations are not ready,
the workflow index, workflow start/mutation routes, bridge-adapter traffic, and
worker-protocol traffic return `503` with `reason: "workflow_v2_blocked"` plus
`blocked_by` and `remediation` instead of accepting traffic that depends on an
incomplete rollout state. Run-scoped debug and history diagnostics stay
available so operators can inspect the broken node.

Native serves one cluster discovery document. It has no
`include=diagnostics` view: the parameter is ignored, and `discovery.mode` is
always `compatibility`. Read the namespace-scoped rollout-safety snapshot,
including `routing_drains`, from `GET /api/system/health`, and the full
operator metrics snapshot from `GET /api/system/operator-metrics`.

Default cluster discovery, liveness, readiness, and runtime bootstrap admission
never build this full snapshot. Their database and CPU work stays fixed as
workflow history and ready-task cardinality grow. Default discovery retains the
compatibility, capability, control-plane, worker-protocol, auth-composition,
limits, and static contract manifests required by public SDK and CLI preflight. Use
`GET /api/system/health` or `GET /api/system/operator-metrics` when detailed
backlog, projection, history, command-contract, and fleet diagnostics are
required.

Native publishes none of the PHP Server's external-execution manifests.
Its `worker_protocol` holds only `version`, `server_capabilities` and
`negotiation`: there is no `external_execution_surface_contract`,
`external_executor_config_contract`, `invocable_carrier_contract`,
`external_task_input_contract` or `external_task_result_contract`, and
`capabilities.external_executor_config_contract` and
`capabilities.invocable_carrier_contract` are `false`. Activity handler
mappings are not supported: setting `DW_EXTERNAL_EXECUTOR_CONFIG_PATH` or
`DW_EXTERNAL_EXECUTOR_CONFIG_OVERLAY` refuses startup (see the configuration
audit table below), and activity polls carry no `task.external_executor`
block. To run work behind an HTTPS endpoint, use a service-call carrier (see
[invocable carriers](#invocable-carriers)), which Native sends itself, or run
an ordinary activity worker that calls the endpoint. The envelope shapes a
service-call carrier exchanges (`external-task-input` and
`external-task-result`) are summarized in
`docs/contracts/external-task-input.md` and
`docs/contracts/external-task-result.md`.

Within worker protocol version `1.17`, `worker_protocol.version`,
`server_capabilities.long_poll_timeout`, and
`server_capabilities.supported_workflow_task_commands` are stable contract
fields. The command-option booleans under `server_capabilities` are additive
worker capability fields. Adding new workflow-task commands or optional
capability booleans is additive; removing or renaming a command or capability
requires a protocol version bump.

Native Server: a worker can send
`X-Durable-Workflow-Server-Capabilities-Digest: <digest>|none` on
worker-plane requests to stop receiving the same `server_capabilities` object
in every answer. When the header names the current digest, each copy of the
current capabilities (top level, or inside a carried poll's `answer`) is
replaced by the digest string. Otherwise each copy is sent in full with an added
`digest` member. Every opted-in answer also carries the current digest in the
same response header. A digest string always names the digest that request
sent, so a worker resolves it against the capabilities it captured when sending
that request. A worker that cannot resolve a digest never repeats a request that
may have changed state (a completion's answer can carry the next leased task):
it keeps that answer and reads the capabilities from `GET /api/cluster/info`;
only a task poll may be sent again without the header. Requests without the
header are unchanged. The full contract is in
`docs/contracts/server-capabilities-digest.md`.

When the server advertises logical workflow turns, workers can also negotiate
`plain_child_turn_inputs` at protocol 1.24 in their registration manifest. A
pending child input on a workflow task or an applied child input in replay
history requires a worker that acknowledged this capability. Read-only replay
uses the capability for the selected history cutoff. The replay-only server
mode can apply pending inputs already recorded by the qualification fixture.

Each committed input in `workflow_task_turn_inputs`, and the claim's
`workflow_task_pending_input`, has the same shape:
`{"history_sequence": <event>, "turn_sequence": <turn>}`. The event at
`history_sequence` is the outcome or application the turn applies:
`ActivityCompleted`, `ActivityFailed`, `ActivityTimedOut`, `TimerFired`,
`SignalApplied` (or `SignalReceived` as a pending input),
`ConditionWaitSatisfied`, `ConditionWaitTimedOut`, `UpdateApplied` or
`UpdateCompleted`. Plain child results, grouped outcomes and command outcomes
are inputs only for workers that negotiate the capabilities below.

Workers can also negotiate `command_outcome_turn_inputs` at protocol 1.24.
When such a worker claims the turn that a service call or an external signal
resumes (`resume_source_kind` `service_call` or `external_signal`), the
command's outcome is the turn's input: `ServiceCallStarted` (a call that
resumes its caller at admission), `ServiceCallCompleted`, `ServiceCallFailed`,
`ServiceCallCancelled`, `ExternalSignalDelivered` or `ExternalSignalFailed`.
It is recorded only when the outcome lies after the previous turn's start and
no later than this turn's start, so it names the turn an SDK infers without it:
the first turn that starts at or after the outcome. Histories without the
input, such as those recorded by Native 3.64.0 or by workers that don't
negotiate the capability, stay valid. A reader that negotiates the capability
still infers the turn when the input is absent. Once a run has such an input,
its workflow tasks, queries and update validations go only to workers that
negotiated the capability. Released SDK readers before this capability refuse
an input whose event they don't recognize, so a worker should advertise it
only once its reader accepts these events.

Workers negotiate `grouped_workflow_turn_inputs` at protocol 1.24 to
receive workflow tasks with pending group outcomes or replay committed group
applications. This check also applies to carried workflow polls, queries, and
update-validation work. A plain child input and a grouped child cancellation
require their respective capabilities. Ordinary tracked work remains available
to workers that only negotiate workflow turns. Group outcome authoring is
disabled by default. After qualifying the reader on the enrolled queues, set
`DW_GROUPED_WORKFLOW_TURN_INPUT_AUTHORING=true` alongside
`DW_WORKFLOW_TURN_ENROLLMENT=true`. A tracked claim with a compatible
registration can author the reader requirement when it schedules the run's
first grouped activity or child operation. Runs with earlier grouped schedules
keep their original replay semantics. Later claims and read-only replays use
the indexed first requirement at their history cutoff. A portable import
rebuilds the lookup from the original scheduling events.

Disabling authoring stops new claims from acquiring this ability. An already
leased capable worker can finish its authorized turn, and marked runs continue
to apply their grouped outcomes in replay-only mode. Replay-only import
validates the recorded scheduling marker and restores the reader requirement
before exposing work from that run.

#### SDK behavior flags

An SDK behavior flag records, inside a run's history, that the SDK changed a
runtime ordering rule from a given logical workflow turn onward. Workers
negotiate the reader at protocol 1.24 by offering `sdk_behavior_flags_reader`
in their registration manifest alongside `workflow_task_turns`. A flagged
workflow task, query or update validation goes only to a registration whose
reader offer was acknowledged. Readers ship in Go SDK v0.18.0, PHP SDK 3.54.0,
Python SDK 2.46.0 and Rust SDK 5.14.0, and later releases.

**When authoring is available.** Release builds through 3.56.0 persist,
replay, export and import flags, but refuse every proposal. Release builds
from 3.57.0 accept proposals, and discovery advertises the separate
`sdk_behavior_flags_authoring` capability in
`worker_protocol.server_capabilities`. A registration response carries it only
next to the `sdk_behavior_flags_reader` acknowledgement, because only that
registration may propose. There is no switch: authoring is on whenever the
server reads flags. A proposal is accepted when all of these hold:

- it is an advancing workflow-task completion at protocol 1.24, not a
  cancellation-scope checkpoint;
- the claim is a logical workflow turn, so the run uses tracked turns
  (`DW_WORKFLOW_TURN_ENROLLMENT=true` for new runs, or a run imported with
  turns);
- the claim was made by the worker's live registration, and that registration
  acknowledged the reader. A replaced registration, even with the same worker
  ID, can't author on the older claim.

The completion carries `"sdk_behavior_flags": ["<sdk>.<flag>"]`. The server
records `SdkBehaviorFlagsActivated` inside the emitting turn, before any
terminal event, returns it as `sdk_behavior_flags_activation`, and repeats it on
an exact retry. The flags take effect from the next logical turn. Refusals are
`409` and write nothing:

| Reason | Meaning |
| --- | --- |
| `sdk_behavior_flags_reader_required` | The claim wasn't made by the live registration that acknowledged the reader. |
| `sdk_behavior_flags_unavailable` | The claim isn't a logical turn, the request is a checkpoint, or the server doesn't read flags. |
| `sdk_behavior_flag_already_active` | A proposed flag is already effective for this turn. |

A malformed set (an empty, padded or repeated ID) is `422
invalid_sdk_behavior_flags`. Upgrade every worker that serves a flagged run's
queue to a reader release before an SDK starts proposing. The full contract is
in the workflow repository's
[SDK behavior flags](https://github.com/durable-workflow/workflow/blob/main/docs/architecture/sdk-behavior-flags.md)
guide.

Workflow task polling returns a leased task plus `workflow_task_attempt`. Clients
must echo both `workflow_task_attempt` and `lease_owner` on workflow-task
`heartbeat`, `complete`, and `fail` calls. Workflow-task completion supports
non-terminal commands such as `schedule_activity`, `start_timer`,
`start_child_workflow`, `cancel_selection_operation`, `complete_update`, and `fail_update`,
plus terminal `complete_workflow`, `fail_workflow`, and `continue_as_new` commands. Workers
use `complete_update` with `update_id` and an optional encoded `result`
after applying an accepted update, or `fail_update` with `update_id`,
`message`, and optional exception metadata when the update handler fails. Poll
responses also expose stable resume
context fields from the durable task payload: `workflow_wait_kind`,
`open_wait_id`, `resume_source_kind`, `resume_source_id`,
`workflow_update_id`, `workflow_signal_id`, `workflow_command_id`,
`signal_name`, `signal_wait_id`, `activity_execution_id`,
`activity_attempt_id`, `activity_type`,
`child_call_id`, `child_workflow_run_id`, `workflow_sequence`,
`workflow_event_type`, `timer_id`, `condition_wait_id`, `condition_key`, and
`condition_definition_fingerprint`. Signal-backed tasks also expose
`signal_arguments` as the same codec-tagged payload envelope used by workflow
start and activity inputs. Fields that do not apply to the leased task are
`null`; pure timer resumes set
`workflow_wait_kind: "timer"`, `open_wait_id: "timer:{timer_id}"`, and
`timer_id` so SDK workers can apply timer-fired history directly. Update-backed
tasks set
`workflow_wait_kind: "update"` and `workflow_update_id` so SDK workers can tie
the task to the accepted update they are applying. Signal-backed tasks set
`workflow_wait_kind: "signal"`, `workflow_signal_id`, `signal_name`, and
`signal_wait_id` so SDK workers can tie the task to the accepted signal or
timer-backed signal wait they are applying, while activity-backed resume tasks
set `workflow_wait_kind: "activity"` and `activity_execution_id` so workers can
apply completed or failed activity history without scanning the full event
stream. Timer-backed condition resumes set `workflow_wait_kind: "condition"`,
`condition_wait_id`, `condition_key`, and
`condition_definition_fingerprint` when the original wait recorded them. If a
cancel or terminate command closes the run while a workflow task
is leased, the next workflow-task
`history`, `heartbeat`, `complete`, or `fail` response returns the worker
envelope with `reason: "run_closed"`, `can_continue: false`,
`cancel_requested: true`, and a concrete `stop_reason` such as `run_cancelled`
or `run_terminated`. The response also includes `run_closed_reason` and
`run_closed_at` from the durable run so external workers can log the exact
closure state that stopped their leased task.

For a two-member activity/timer selection, a worker can send
`cancel_selection_operation` with the recorded selection group, losing member
coordinates, and durable operation identity. Native preserves the recorded
`SelectionResolved` winner. If the loser is still open, Native cancels it and
records `SelectionOperationCancelled` in the same fenced completion. A losing
operation that already settled keeps its outcome. The command applies during
workflow-task completion.

An activity retry keeps both members in the selection. A terminal activity
failure can win the selection and records its exact `ActivityFailed` event
as the resolution. A failure reported by an activity after the timer has won
preserves the timer's winner and does not schedule another workflow task.
Worker discovery and the registration receipt advertise this contract with
`activity_timer_selection` set to `1`.

A selection has two members. `server_capabilities.selection_member_pairs`
lists the member kinds that can be paired, each pair in either order:
activity and timer, child and signal, child and condition, group and signal,
group and condition, two signals, and (since Server #1808) child and timer,
group and timer, and timer and condition. A group is an `all()` group of
children. Any other pair is refused with `422
development_selection_shape_unqualified`. A worker that finds no list
assumes the first six. A timer that loses to a child, a group or a
condition can be cancelled with `cancel_selection_operation` as above. A
timer that fires while a receipt-ordered condition member is still open is
recorded as `SelectionCandidateReady`, as a child's close is, and the
condition decides first.

Start-boundary command ordering is part of the worker replay contract. When a
signal or update is accepted after the run is persisted but before the first
workflow task is polled, the server still records and returns `WorkflowStarted`
before `SignalReceived` or `UpdateAccepted`. SDK workers can initialize workflow
state before applying command handlers during replay; commands sent before a
workflow ID is bound remain rejected as `instance_not_found`.

Activity task polling returns a leased attempt identity. Clients must echo both
`activity_attempt_id` and `lease_owner` on activity `complete`, `fail`, and
`heartbeat` calls. When the activity execution has timeout deadlines configured,
the poll response includes a `deadlines` object with UTC timestamps and six
fractional digits for `schedule_to_start`, `start_to_close`, `schedule_to_close`,
and/or `heartbeat`. Configured workflow deadlines are included as `run` and
`execution`, copied from the original durable run. Missing deadlines are omitted;
polling, observation and runtime renewal do not invent or restart them.
Workers should use these deadlines to self-cancel before the server enforces the
timeout. The server runs `activity:timeout-enforce` periodically to expire
activities that exceed their deadlines. Heartbeats accept `message`, `current`,
`total`, `unit`, and `details` fields; the server normalizes them to the package
heartbeat-progress contract before recording the heartbeat.

#### Avro JSON activity-worker input

Native Server 3.55.0 and later can accept an Avro JSON envelope,
`{"codec": "avro-json", "value": <Value datum>}`, in one payload member of each
activity-worker write route: `result` on `complete`, `failure.details` on
`fail`, and `details` on `heartbeat`. This option is off by default. Set
`DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED=true` to turn it on. The worker
must authenticate; `DW_AUTH_DRIVER=none` gets `403 avro_json_requires_identity`.
The server converts the envelope to the binary envelope, keeping each map's
member order, before it validates or records anything, so storage, history
and export hold exactly what a binary worker sending the same value in the
same map order would produce. When the switch is
on and authentication is enforced, discovery publishes
`capabilities.avro_json_activity_worker_input_v1`,
`{"supported": true, "version": 1}`. With the switch off, every one of these
members refuses `avro-json` with `422 unsupported_payload_codec` and writes
nothing. The [Avro JSON ingress contract](contracts/avro-json-ingress.md)
defines the bounds and rollout rules.

#### Avro JSON workflow-worker input

Native Server 3.55.0 and later can accept an Avro JSON envelope,
`{"codec": "avro-json", "value": <Value datum>}`, in every payload member a
workflow worker writes:

- the command payloads (`result`, `arguments`, `entries`, `request_payload`)
  on `…/workflow-tasks/{id}/complete` and on the cancellation-scope
  checkpoint;
- the activity `result` and the command payloads on
  `…/activity-tasks/{id}/continuation/complete`, versions 1 and 2;
- `result_envelope` on `…/query-tasks/{id}/complete`.

This option is off by default. Set
`DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED=true` to turn it on. The worker
must authenticate; `DW_AUTH_DRIVER=none` gets `403 avro_json_requires_identity`.
The server converts each envelope to the binary envelope, keeping each map's
member order, before it reads the task, and computes every request digest,
including the continuation receipt's, over the converted body. Storage,
history and export therefore hold exactly what a binary worker sending the
same value in the same map order would produce, so a side-effect or
local-activity result replays in the order the workflow first saw. When the switch is on and authentication is enforced, discovery
publishes `capabilities.avro_json_workflow_worker_input_v1`,
`{"supported": true, "version": 1}`. With the switch off, every one of these
members refuses `avro-json` with `422` and writes nothing. The
[Avro JSON ingress contract](contracts/avro-json-ingress.md#workflow-worker-input-admission)
lists the members and defines the bounds and rollout rules.

#### Avro JSON workflow-task responses

Native Server 3.55.0 and later can send a workflow worker every payload of
its workflow-task responses as Avro JSON. That covers:

- workflow polls and offers, `…/history` pages and carried workflow polls;
- the continuation v1 history and the v2 `continuation_tail`;
- query tasks and update-validation tasks.

This option is off by default. Set
`DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED=true` to turn it on. It also
requires `DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED=true`, and startup is
refused without it. The profile is advertised only when worker authentication
is enforced, in the worker `server_capabilities`, as
`{"supported": true, "version": 1}` under
`avro_json_workflow_task_responses_v1` and, from 3.57.0,
`{"supported": true, "version": 2}` under
`avro_json_workflow_task_responses_v2`.

A worker opts in by registering either flag; both grant the same projection.
It then sends its `registration_token` on each poll, history, continuation
and completion request. Every map arrives with its members in the order of
the stored binary's entries, which is the order its writer sent. A worker
that writes the members back to binary in the order received gets the stored
bytes, so it sees what a binary worker sees, across a mixed fleet or a
rollback. Version 2 is the promise of that order: a worker that relies on it
lists `avro_json_workflow_task_responses_v2` only when it is advertised. See
[map order](contracts/avro-json-workflow-task-responses.md#map-order).

Each response converts whole, or falls back to the ordinary binary response
and is counted in `dw_avro_json_workflow_task_fallbacks_total{surface,reason}`.
A history page that would exceed `DW_MAX_PAYLOAD_BYTES` is read again with
fewer events instead, and its next-page token continues from there. Stored
rows, receipts and history stay binary. See the
[workflow-task response contract](contracts/avro-json-workflow-task-responses.md).

#### Strict Avro JSON activity workers

Native Server 3.55.0 and later can serve an activity worker that has no binary
Avro decoder. The worker registers with the capability `avro_json_strict_v1`
alongside `avro_json_activity_arguments_v2` (or `_v1`) and
`activity_delivery_release_v1`, lists no workflow types, and carries its
`registration_token` on every activity poll. Workflow workers are covered
[below](#strict-avro-json-workflow-workers). The server never sends that
worker binary Avro: each poll returns the task with Avro JSON `arguments`, or
an ordinary empty answer. This option is off by default. Set
`DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED=true`, together with
`DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED=true` and
`DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED=true`; Native refuses to start
with the strict switch on and either of the others off.

A registration the server cannot serve this way is refused with
`409 avro_json_strict_unavailable` and a `detail` naming the reason. An
accepted one is confirmed by `"avro_json_strict": {"capability":
"avro_json_strict_v1", "version": 1, "phase": "activity"}` in the reply
(version 2, adding `phases`, when strict workflow workers are also on). A
strict worker must not poll without that confirmation; the reply's
`capabilities` list echoes stored flags on any server and is not one. A task
whose arguments cannot be sent as Avro JSON (an external payload, a non-Value
binary, or arguments over the payload limits) is returned to its queue with no
attempt spent and is never offered to a strict worker again; binary workers on
the same queue still claim it. The strict poll that declined it stays open
until it can deliver another task or its wait ends, so a queue of such tasks
never makes a strict worker poll in a tight loop. Such tasks are shown as
`avro_json_strict` in the run's activity listing and the task-queue
description, and counted by `dw_avro_json_strict_declines_total{reason}` on
`/metrics`. The reason `arguments_over_budget` means the arguments exceed
`DW_V2_LIMIT_PAYLOAD_SIZE_BYTES` or `DW_MAX_PAYLOAD_BYTES`;
`response_over_budget` means only the worker's capability-digest headers push
the response past `DW_MAX_PAYLOAD_BYTES`. Strict mode never fails a task. Keep
at least one binary-capable worker on any queue where arguments may exceed the
limits. The [strict-mode contract](contracts/avro-json-strict-mode.md) defines
the refusals, the client rules and rollback.

#### Strict Avro JSON workflow workers

Native Server 3.55.0 and later can also serve a workflow worker that has no
binary Avro decoder. This option is off by default. Set
`DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED=true`, together with
`DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED=true` and
`DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED=true`; Native refuses to start
with the strict switch on and either of the others off.

The worker registers `avro_json_strict_v1` with
`avro_json_workflow_task_responses_v2` (or `_v1`), lists its workflow types, and sends its
`registration_token` on every poll, history, continuation and completion
request. An accepted registration is confirmed with `"avro_json_strict":
{"capability": "avro_json_strict_v1", "version": 2, "phase": "workflow",
"phases": […]}`. A strict worker must not poll without it.

Every workflow, update-validation and query task it receives is Avro JSON, or
nothing. When a workflow task is claimed for it, the server first checks that
every payload in the run's history converts. A run whose history holds an
external payload, a protected or other non-Value frame, or an event over the
bounds is marked strict-ineligible (`history_not_inline`, `history_not_value`
or `history_over_budget`) and left ready for a binary-capable workflow worker
on the queue, with no attempt spent. Queries and update validations it cannot
read are left to other workers. A task whose first response cannot fit is
returned with no attempt spent and marked `response_over_budget`. Marked tasks
are shown as `avro_json_strict` on the run's description and the task-queue
description, and counted by `dw_avro_json_strict_declines_total{reason}`.
Strict mode never fails a task: keep at least one binary-capable workflow
worker on any queue where history may hold such payloads. See
[strict-mode phase 2](contracts/avro-json-strict-mode.md#phase-2-workflow-workers).

A worker that negotiated Native's activity delivery admission can receive
`admission_required: true` on an ordinary remote activity poll. Admit the
delivery before invoking the callback, or release it during shutdown to return
it to its queue without spending an application attempt.
See the [activity delivery admission contract](contracts/activity-delivery-admission.md).

The optional `activity_lease_renewal` capability is available only with an
installed bridge implementing runtime renewal. When discovery explicitly
returns `true`, a worker can send its original `activity_attempt_id` and
`lease_owner` to `POST /api/worker/activity-tasks/{id}/renew-lease` using the
same namespace and worker credentials. A successful response contains
`lease_renewed: true`, `can_continue: true`, the original task/run/execution/
attempt/owner identity, `lease_expires_at`, `server_time`, and
`heartbeat_recorded: false`. Validate that identity and charge the request's
elapsed time against the returned grant before executing or publishing work.
An HTTP success alone is not execution authority. A lost required worker
session, expired lease or elapsed business deadline refuses renewal; this
operation cannot revive a claim. Missing capability retains the existing
lease/heartbeat behavior and requires no new protocol floor.

Runtime renewal records no application progress or durable history. Only an
actual acknowledged application heartbeat may advance its originally recorded
heartbeat interval. Workers must preserve the original run, execution and
activity deadlines, keep renewal active during argument loading and result
publication, and recheck authority before every terminal HTTP retry. A late
outcome is refused before resolving an external result. The package also needs
to validate authority under its mutation locks; a preflight response is not a
reservation. The automatic-worker and published long-activity acceptance for
this optional candidate remain tracked in Workflow #878.

When a run-level cancel or terminate command stops a leased activity task,
heartbeat, complete, and fail responses include `run_closed_reason` and
`run_closed_at` alongside `cancel_requested: true`.

When a run's own code closes it with `complete_workflow`, `fail_workflow` or
`continue_as_new` (native Server 3.9.0 and later, Core workflow#1117), the
close settles the activities and timers the run still has open, in the same
transaction and before the terminal event. An open activity, such as a
`select()` loser the workflow never awaited, gets `ActivityCancelled` with
`cancellation_reason: "run_closed"`, and its attempt and task are cancelled.
Each pending timer, including a wait's timeout timer, gets `TimerCancelled`.
Nothing is appended after the terminal event. A late heartbeat or lease
renewal for such an activity answers `reason: "run_closed"` with
`can_continue: false` and `cancel_requested: true`. A late `complete` or `fail`
is refused with `409`, `outcome: "ignored"`, `recorded: false`,
`reason: "run_closed"` and `activity_status: "cancelled"`. Workers must treat
it as final and not retry. Replay must ignore an `ActivityCancelled` whose
`cancellation_reason` is `run_closed`: the workflow never observed it, so it
never resolves a selection, a parallel group member or an activity outcome.
This close also cancels an activity scheduled with the `abandon` cancellation
policy. Native keeps such an activity running only past a cooperative
cancellation's close, and never writes the `abandoned_activities` list that
Core writes for one. Children are not
settled: they follow their parent-close policy. Published PHP 2.x left this
work open, so a workflow that needs a loser's effect must await it before
returning.

When a run continues as new while children it started are still open (native
Server 3.14.0; Server #1184, Core workflow#868 in Workflow 2.26.0), the
continued run takes over their supervision in the same transaction. The child
link, child call, child identity, deadlines and `parent_close_policy` stay as
recorded, and the child's `WorkflowStarted` still names the run that started
it. The continued run gets no handle on the child or its result, and its
description and links do not list it. When the chain's final run completes,
fails, times out, is cancelled or is terminated, it applies each handed-over
child's `request_cancel`, `terminate` or `request_cancellation` policy to the
child's current run, following the child across its own continue-as-new, and
records `ParentClosePolicyApplied` or `ParentClosePolicyFailed` (and
`ParentCloseCancellationRequested` for `request_cancellation`) in its own
history. `abandon` stays `abandon`. A run that continues again passes on every
child it still supervises. A handed-over child that closes appends nothing to
the closed predecessor and creates no task for it. One that fails while a run
of the chain still supervises it is retried under the retry policy the
starting run recorded, with the same call and attempt count; the retry's
`WorkflowStarted` names the original parent and sequence, the predecessor's
history is not changed, and supervision follows the retry run. Once the chain
has closed, a child's failure is final. A run that continued before this
change recorded no supervision, so its children are left running as before.
Native keeps each transfer, with the columns of Core's
`workflow_child_supervisions`, in its own `dw_child_supervisions` table; no
link listing, description or export shows it.
Published PHP 2.x applies no policy to a child whose parent continued as new.

### Schedules
- `GET /api/schedules` — List schedules with visibility filters and cursor paging
- `POST /api/schedules` — Create schedule
- `GET /api/schedules/{id}` — Describe schedule
- `PUT /api/schedules/{id}` — Update schedule
- `DELETE /api/schedules/{id}` — Delete schedule
- `POST /api/schedules/{id}/pause` — Pause schedule
- `POST /api/schedules/{id}/resume` — Resume schedule
- `POST /api/schedules/{id}/trigger` — Trigger immediately
- `POST /api/schedules/{id}/backfill` — Backfill missed runs

A scheduled, backfilled or drained buffered occurrence starts its run under a
deterministic workflow ID, so an application can derive the run for an occurrence
([#599](https://github.com/durable-workflow/server/issues/599)):

```text
schedule.ns:{namespace digest}:{schedule ID byte length}:{schedule ID}:backfill:{occurrence Unix seconds}
```

The namespace digest is the first 32 hex digits of the SHA-256 of the
schedule's namespace name, so equal schedule IDs in two namespaces name
different runs. A schedule ID that would make the workflow ID longer than 191
characters, or that uses a character outside `A-Z a-z 0-9 . _ : -`, is replaced
by `h:{SHA-256 of the schedule ID, 64 hex}`. For example, schedule `nightly` in
namespace `default` at `2026-11-18T09:00:00Z` starts
`schedule.ns:37a8eec1ce19687d132fe29051dca629:7:nightly:backfill:1794992400`.
The suffix reads `backfill` for every occurrence. If the
run for an occurrence already exists, a repeated fire of it records the skip
`already_fired_occurrence` and starts nothing. A manual trigger has no
occurrence, so its run gets a generated ULID. Runs started before this change
keep their generated IDs.

Each item of the schedule list also has
counters, latest-instance identity, a nullable current-run summary and the stored
`last_skip_reason` / `last_skipped_at` pair. The reason is nullable complete text
with at most 64 Unicode scalars / 256 UTF-8 bytes. The nullable UTC timestamp
preserves six fractional digits, for example `2026-11-05T12:00:01.123456Z`, and
matches describe's `info.last_skipped_at`. Invalid or oversized stored values
return HTTP 503 `storage_unavailable`. A later successful fire preserves an
earlier skip, so this pair is not the latest overall dispatch outcome. The
dispatch summary has its own authority below. An empty list cannot prove
support for either contract.

Native list rows and describe responses also carry a top-level
`dispatch_summary` v1. Older producers omit it. The complete object contains
`version`, `state`, `last_outcome` and `buffered_actions_count`:

| State | Last outcome | Current buffer count |
| --- | --- | --- |
| `known` | Complete recorded dispatch | Integer from 0 through 9007199254740991 |
| `never` | `null`, established only by new creation | `0` |
| `unavailable` | `null`, including legacy or invalid stored authority | `null` |

A known outcome has exactly `id`, `outcome`, `recorded_at`, `reason`,
`workflow_instance_id` and `workflow_run_id`. Outcomes are `started`, `buffered`,
`skipped` or `failed`. Started outcomes name the new workflow instance (a
generated ULID, or an occurrence's deterministic ID above) and its run's
uppercase ULID, and have a null reason. Other outcomes have null workflow identities. Skipped and failed
outcomes keep the complete reason, including empty strings and whitespace;
buffered outcomes have a null reason. Times are UTC with six fractional digits.
The complete summary is bounded to 4096 serialized UTF-8 bytes. An outcome that
cannot fit the complete contract replaces earlier authority with unavailable
without changing the underlying scheduling operation or truncating its reason.

A valid unavailable summary overrides older legacy outcome evidence. Absent,
null, partial or unsupported summaries provide no v1 authority. A later describe
owns the whole summary, including absence or null; do not merge it with a list
snapshot. Count-only buffer changes retain the outcome ID and time, so a buffered
outcome can coexist with a current count of zero. Neither timestamp ranking nor
the latest-workflow pointer determines the latest dispatch. Current workflow
execution status remains separate. Native schema upgrades leave existing rows
unknown and do not reconstruct summaries from legacy arrays.

Schedule listing is namespace-scoped and never returns deleted schedules. The
optional `status` (`active` or `paused`) and `workflow_type` filters are exact
matches. `query` accepts equality predicates joined by `AND` for
`ScheduleId`, `Status`, `WorkflowType`, `TaskQueue`, `Note`, and registered
search-attribute names. String literals use quotes; number and boolean literals
retain their JSON types. Other operators and fields are rejected instead of
being ignored. All supplied filters combine with AND semantics.

`page_size` defaults to 50 and accepts 1 through 200. Results use the stable
order `created_at DESC, schedule_id ASC`. A non-null `next_page_token` is an
opaque, signed keyset cursor; pass it back unchanged with the same namespace,
status, workflow type, and visibility query. `page_size` may change between
pages. A null token terminates traversal. Malformed, cross-namespace,
filter-mismatched, and stale cursors return typed errors with `reason`, `field`,
`errors`, and `last_safe_cursor` evidence. A cursor becomes stale when its
anchor schedule is deleted or no longer matches the original filtered set;
restart the traversal without a token in that case.

### Activity Failure Types

Native projects an optional `failure_type` on activity failure summaries in
run describe, public history event metadata, and export failure records.
Worker failures use the exact reported type. Server activity deadline events
use `ActivityTimedOut` and carry the recorded `timeout_kind`. Records without
typed evidence omit the field. The recorded exception class remains available,
and public history and export keep the original event payloads for replay.

### Task Queues
- `GET /api/task-queues` — List task queues
- `GET /api/task-queues/{name}` — Task queue details, pollers, and recent add/dispatch flow

On the native Rust server, `GET /api/task-queues` returns one page of at most
100 queues, ordered by the bytes of their names. `page_size` (1 to 100, default
100) sets the page length. The response's `next_page_token` (null on the last
page) is passed back as `next_page_token` to read the next page. A queue is
listed if it has workflow tasks, a worker registration or a dispatch pause. An
out-of-range `page_size` is refused with `422 invalid_page_size`, and a token
the server did not issue with `400 invalid_page_token`.

Native Server reports `stats.type_coverage` on both task queue responses and
`operator_metrics.backlog.type_coverage` on `GET /api/system/operator-metrics`.
It counts due workflow and activity tasks for open runs. The report separates
tasks on queues without active pollers (`no_active_poller_count`) from tasks
whose exact, case-sensitive type is absent from the active registrations
(`unsupported_type_count`). Tasks without enough stored identity to classify
are counted in `unclassified_count`. The `by_type` list gives counts by
queue, task kind, type, and reason. It contains up to `type_limit` entries.
`types_truncated` indicates additional groups, which are included in the
totals. Type coverage only describes advertised types. Worker capacity, build
compatibility, and dispatch pauses have their own diagnostics.

On `GET /api/workflows`, an open run can include `unsupported_ready_task`
with the `task_queue`, `task_kind`, and exact `type` of one affected ready
task. Each workflow page checks only its own runs. Missing types are reported
when the queue has an active registration. A ready activity on a queue with
no worker registrations also appears here, with `reason: "no_registered_worker"`.

Native run describe (`GET /api/workflows/{id}` or
`GET /api/workflows/{id}/runs/{run}`) returns a `findings` array when a
pending activity is on a queue with no active pollers
(`pending_activity_queue_without_active_pollers`) or its exact type is absent
from the active registrations (`pending_activity_type_unsupported`). Each
finding identifies the queue, activity type, and activity execution.
Describe examines up to ten registrations with active status per queue and
shows up to twenty advertised types per fresh worker. If the indexed roster
or its fresh workers' type data exceeds the read budget, describe omits the
routing finding. Debug and the workflow list provide additional evidence.
- `GET /api/task-queues/{name}/activity-dispatch` — Whether activity dispatch on the queue is paused (native only)
- `POST /api/task-queues/{name}/activity-dispatch/pause` — Pause activity dispatch, with an optional `reason` (native only)
- `POST /api/task-queues/{name}/activity-dispatch/resume` — Resume activity dispatch (native only)

A native Server that advertises `task_queue_activity_dispatch_pause` can hold
new activity dispatch on one queue of one namespace. Ready activity tasks stay
ready with no attempt used, activity deadlines keep running, activities
already leased finish normally, and workflow, signal, query and update
delivery is unchanged. The pause is durable and records who paused and
resumed the queue and when. It is not a concurrency cap: a cap setting of `0`
never pauses a queue. See
[the contract](contracts/task-queue-activity-dispatch-pause.md).

Task queue responses include an `admission` object that shows whether the
workers of a queue can take more work. The workflow and activity entries
report the number of active workers, the slots that these workers registered,
the leased and ready tasks, the available slots and a `status`:

| `status` | Meaning |
| --- | --- |
| `accepting` | At least one slot is free. |
| `saturated` | Every slot is taken. |
| `no_slots` | The active workers registered no slots for this kind of task. |
| `no_active_workers` | No worker with a fresh heartbeat polls the queue. |

The Server itself doesn't limit leases or dispatches, so the `server_max_…` and
`server_remaining_…` fields are `null`. It
[refuses to start](#settings-native-refuses) with a setting that asks for
such a limit. To run fewer tasks at a time, lower the slots of the workers. To
hold a queue, pause its activity dispatch.

The query-task entry reports the approximate number of pending queries on the
queue, the limit, the capacity that is left in the namespace, and whether it is
`accepting` or `full`.

### Search Attributes
- `GET /api/search-attributes` — List search attributes
- `POST /api/search-attributes` — Register custom attribute
- `DELETE /api/search-attributes/{name}` — Remove custom attribute

### Long-Lived History Operations

Run detail exposes `history_event_count`, `history_size_bytes`,
`history_fan_out`, `history_budget_pressure`, and the dimensions that caused
pressure. The default warning is 8,000 events, 4 MiB of serialized history,
or fan-out of 160. Continue-as-new is recommended at 10,000 events, 5 MiB,
or fan-out of 200. Reaching any one dimension changes the pressure state.
The Server does not cap history per run. `DW_MAX_HISTORY_EVENTS` has no
effect: no Server release has read it, so setting it does not limit anything.
Continue-as-new from workflow code is what bounds a long-lived history.

Plan a continuation when a run reaches `approaching`. Carry the state needed
by the next run explicitly through the SDK's continue-as-new command, and
check the resulting run chain. Watch workflow-task latency, repairs and
backlog alongside the budget. A growing history can increase task latency
even while every result remains correct. If a backend outage interrupts a
worker, restore database readiness and ensure a compatible worker is running
on the recorded queue before considering manual intervention. Do not delete the
run or referenced external payloads to clear a backlog. Retention applies
to closed-run history and must preserve payloads still referenced by active
runs.

The published-artifact qualification in Server #237
measured both event and serialized-size thresholds on MySQL and PostgreSQL,
plus replay of an exported 10,010-event history. Its recovery record
covers a worker replacement after PostgreSQL interruption and a targeted
retention pass. Those observations support the default guidance for the
tested artifacts and limits; they do not set a capacity promise for other
workflow shapes or hardware.

### Prometheus scrape and autoscaling

The native Server serves `GET /metrics` in Prometheus text format 0.0.4
(`Content-Type: text/plain; version=0.0.4`). Workers poll for tasks, so a
worker Deployment scaled to zero emits no metrics of its own. These series are
read from the Server's task rows, so due work is visible while no worker runs,
and an autoscaler can start the first worker. Published PHP 2.x has no such
route; its `GET /api/system/prometheus-metrics` stays the admin-only JSON
summary.

**Authentication.** Scrape with the scrape-only `metrics` role:

- `DW_METRICS_TOKEN`, a server-wide bearer token that can read `GET /metrics`
  for any namespace and reaches no other route. Startup refuses a value equal
  to `DW_AUTH_TOKEN` or any role token.
- or a database runtime credential with `"roles":["metrics"]` and a `tenant`,
  which reads only its own namespace's scrape
  (`DW_RUNTIME_CREDENTIALS_ENABLED=true`).

An admin token can also scrape. The control-plane version header is optional
on this route; a version other than `2` is still refused.

**Namespace.** Each scrape reads one namespace: the `X-Namespace` header, else
the `namespace` query parameter, else `default`. Storage-backed samples carry a
`namespace` label, so one Prometheus job per namespace merges cleanly. In a
Prometheus scrape config, pass `params: {namespace: [orders]}`.

**Availability.** A failed storage read fails the whole scrape with HTTP 503
and no samples, so Prometheus records the target as down (`up == 0`) and the
series go stale. Missing telemetry is never rendered as an empty queue or as
unlimited capacity.

**Cardinality.** Labels are namespace, task queue, task kind (`workflow` or
`activity`), build id, workflow type, activity type and fixed state names.
Workflow, run and task identifiers are never labels. Each family reports at
most 100 task queues (by name), and at most 10 build ids per queue and kind;
further build ids are summed under `build_id="__other__"`. The workflow and
activity families report at most 100 label sets each. `dw_metrics_series_limit`,
`dw_metrics_series_observed` and `dw_metrics_series_truncated` (by `family`:
`task_queues`, `activity_retries`, `workflows`, `activities`) disclose
truncation.

#### Request timing

Scrape each Server replica's default namespace with the instance-wide
`DW_METRICS_TOKEN` or an instance-wide admin token. The process-local
`dw_http_request_duration_seconds` histogram counts completed HTTP responses
by route template, numeric response status, and kind. It starts at the router
and ends when the response is ready. That includes admission, handler work and
response preparation. Network transit and response streaming occur outside that
interval. Tenant-bound credentials receive their namespace metrics only.

`kind="worker_poll"` covers the POST endpoints for workflow, activity, query,
and update-validation polls, including time spent waiting for a task.
`kind="request"` covers other requests. A histogram with
`route="__overflow__",status="other"` identifies observations merged after the
512-combination budget is reached. Counts reset when the Server restarts.

Compare equivalent route and response-status groups over the same interval.
For example, this query shows the Server-side p95 for successful workflow detail
requests.

```promql
histogram_quantile(0.95,
  sum by (le) (rate(dw_http_request_duration_seconds_bucket{
    route="/api/workflows/{workflow_id}",status="200",kind="request"
  }[5m])))
```

In a Prometheus export of the Python SDK histogram, compare this with
`durable_workflow_client_request_duration_seconds_bucket` for
`route="/workflows/{workflow_id}",status_code="200"`. The client includes
the HTTP transport and intermediary time. Plot the two distributions
side by side. Percentiles summarize different samples and cannot be
subtracted to calculate network latency. For worker polling, compare the
corresponding poll route with `kind="worker_poll"`. [Python SDK metrics reference](https://github.com/durable-workflow/sdk-python/blob/main/docs/reference/metrics.md)

Set `DW_HTTP_ACCESS_LOG=true` to emit one JSON record per completed response
to stderr. It contains `event="http_access"`, the route template, method,
status, kind and `duration_seconds`. Unmatched routes share
`__unmatched__`. The log records route templates and response metadata only.
Use the deployment's log retention settings when enabling access logs.

#### Task queue series

Labels: `namespace`, `task_queue`, `task_kind`, and `build_id` where shown.
A workflow task's `build_id` is its own compatibility marker, else its run's,
as the build-id rollout view groups pending workflow tasks. Activity tasks are
not routed by build id and carry `build_id=""`. Unversioned work also carries
`build_id=""`.

| Series | Labels | Meaning |
| --- | --- | --- |
| `dw_task_queue_ready_tasks` | queue, kind, build | Ready tasks, due now or later. |
| `dw_task_queue_due_tasks` | queue, kind, build | Ready tasks whose availability time has passed: work waiting for a worker now. |
| `dw_task_queue_delayed_tasks` | queue, kind, build | Ready tasks scheduled for later (retry backoff, delayed work). Not a reason to scale up. |
| `dw_task_queue_leased_tasks` | queue, kind, build | Tasks leased to a worker and not yet completed. |
| `dw_task_queue_expired_leases` | queue, kind, build | Leased tasks whose lease expired and awaits repair. |
| `dw_task_queue_oldest_due_task_age_seconds` | queue, kind, build | Seconds the oldest due task has been ready (its ready origin, or its availability time when later); `0` with no due task. Absent when due tasks have no recorded readiness time. |
| `dw_task_queue_dispatchable_tasks` | queue, kind, build | Due tasks that admission lets a worker lease now. This is the scale-up signal. |
| `dw_task_queue_admission_state` | queue, kind, `state` | `1` for the current state, `0` for the others: `accepting` (a budget applies and has capacity), `throttled` (a budget is exhausted or dispatch is paused) or `unlimited`. |
| `dw_task_queue_admission_remaining_capacity` | queue, kind | Tasks the admission budget still lets workers lease. Absent when unlimited. |
| `dw_task_queue_activity_dispatch_paused` | queue | `1` while an operator pause holds activity dispatch on the queue. |
| `dw_task_queue_active_pollers` | queue, build | Workers registered on the queue with a fresh heartbeat. `0` (with `build_id=""`) when none runs. |
| `dw_task_queue_worker_slots` | queue, kind | Concurrent task slots the fresh workers declare. |
| `dw_task_queue_available_worker_slots` | queue, kind | Free slots the fresh workers last reported. |

A queue is reported while it has ready or leased tasks, a fresh worker or an
activity dispatch pause. When a queue drains and its workers stop, its backlog
series disappear; sum them in queries (`sum(...)` of nothing is no data, so
add `or vector(0)`).

Native enforces no server-side lease or dispatch budgets, so its admission
state is `unlimited` except while an operator pause
([`POST /api/task-queues/{task_queue}/activity-dispatch/pause`](contracts/task-queue-activity-dispatch-pause.md))
holds a queue's activity dispatch: the activity kind is then `throttled` with
remaining capacity `0`, and its dispatchable tasks are `0` however large the
due backlog grows.

#### Retry and schedule series

| Series | Labels | Meaning |
| --- | --- | --- |
| `dw_activity_retrying` | queue | Activities waiting for a retry attempt after a failed attempt. |
| `dw_activity_oldest_retrying_age_seconds` | queue | Seconds since the oldest retrying activity first started; `0` with none. |
| `dw_activity_failed_attempts` | queue | Failed activity attempts of retained runs. Retention pruning lowers it. |
| `dw_schedules` | `state` (`active`, `paused`) | Schedules by state. |
| `dw_schedules_missed` | — | Active schedules whose next fire time passed without firing. |
| `dw_schedule_oldest_missed_age_seconds` | — | Seconds since the most overdue next fire time; `0` with none. |

Schedule fire, failure and skip totals are not exported. The stored totals
cover only existing schedules, so they fall when a schedule is deleted; they
are not counters.

#### Run and activity series

These are the families of the JSON `GET /api/system/prometheus-metrics`
summary, labeled by `task_queue` and `workflow_type` (plus `activity_type` for
activities). They count rows retained in visibility, so retention pruning
lowers them; they are gauges, not counters.

| Series | Meaning |
| --- | --- |
| `dw_workflow_runs_retained` | Retained runs of the queue and type. |
| `dw_workflow_runs{status}` | Retained runs by `status`: `running`, `completed`, `failed`, `cancelled`, `terminated`. |
| `dw_workflow_run_duration_seconds` | Histogram of closed run durations (buckets 0.1 to 900 seconds). |
| `dw_activity_executions_retained` | Retained activity executions. |
| `dw_activity_executions{status}` | Executions by `status`: `running` (pending or running), `completed`, `failed`, `cancelled`. |
| `dw_activity_execution_duration_seconds` | Histogram of closed execution durations. |

Because pruning lowers the histogram counts, which Prometheus reads as a
counter reset, use them for ratios and quantiles over a window rather than
`rate()` across retention passes.

#### Scale workers from zero

Scale a worker Deployment on work it could take now plus work it holds.
This example uses one scrape target for the `orders` namespace.

```promql
(
  sum(dw_task_queue_dispatchable_tasks{namespace="orders",task_queue="orders"})
  + sum(dw_task_queue_leased_tasks{namespace="orders",task_queue="orders"})
)
or (vector(0) and on() up{job="durable-workflow-server"} == 1)
```

Use the scrape job for that namespace in the `up` selector. If a job scrapes
several namespaces, add a target label to identify the matching scrape. When
the queue has no series, a healthy scrape yields zero and an unavailable
scrape leaves the result empty.

With a target of the worker's concurrent slots per replica, the first started
workflow makes this `1` and wakes one worker; when every task is completed it
returns to `0` and the autoscaler can scale back to zero after its cooldown.
Delayed tasks (retry backoff) never add replicas, and a throttled queue's
growing due backlog contributes nothing until its admission reopens, so the
autoscaler does not add workers that cannot take work. Both series come from
the same rows, so they are present or absent together. To scale one build-id cohort, add its `build_id` label; follow the
[build-id rollout guidance](https://durable-workflow.com/docs/polyglot/worker-build-id-rollout#pending-workflow-tasks-by-cohort)
before scaling a cohort to zero, because pending work pinned to an older
build needs a compatible worker even when the queue total looks idle.

KEDA's Prometheus scaler, a Prometheus `ServiceMonitor` and the values for the
Helm chart are in [`k8s/helm/examples/autoscaling`](../k8s/helm/examples/autoscaling).

## Authentication

Set the `X-Namespace` header to target a specific namespace (defaults to `default`).
Requests that name a namespace which is not registered receive a `404` with
`reason: "namespace_not_found"`; register the namespace via
`POST /api/namespaces` before directing traffic to it. The namespace
administration endpoints (`/api/namespaces/**`), cluster discovery
(`/api/cluster/info`), and the unauthenticated `/api/health` and `/api/ready`
probes are exempt from this check.

### Token Authentication

For production, prefer role-scoped tokens:

```env
DW_AUTH_DRIVER=token
DW_WORKER_TOKEN=worker-secret
DW_OPERATOR_TOKEN=operator-secret
DW_ADMIN_TOKEN=admin-secret
DW_VIEWER_TOKEN=viewer-secret
```

`worker` tokens can call `/api/worker/*` and `/api/cluster/info`. `operator`
tokens can call workflow, history, schedule, search-attribute, task-queue,
worker-read, namespace-read, `GET /api/system/*` and diagnostic
`/api/worker/register` endpoints. `admin` tokens can also call admin
operations such as `POST /api/system/*`, namespace create/update/delete,
runtime credentials, worker deletion and history import.

The native Server also has a read-only `viewer` role (`DW_VIEWER_TOKEN`, or a
runtime credential with `"roles":["viewer"]`). A viewer can make every `GET`
request an operator can make, including workflow, run, history, schedule,
task-queue, worker and namespace reads, every `GET /api/system/*` diagnostic
and dashboard read (unless it is a runtime credential bound to a tenant), and
`GET /api/cluster/info`. It can also run workflow
queries (`POST /api/workflows/{id}/query/{name}` and the selected-run form),
because a query is a read by contract. Every other request is refused with
`403` and `reason: "forbidden"`: starting, signalling, updating, cancelling,
terminating, repairing, redriving or archiving a workflow, and every schedule,
task-queue, search-attribute and system change. `DW_VIEWER_TOKEN` must differ
from every other token, and setting it does not change the access of
`DW_AUTH_TOKEN`.

The native Server also accepts a scrape-only `metrics` role
(`DW_METRICS_TOKEN`, or a runtime credential with `"roles":["metrics"]`). It
reads `GET /metrics` and nothing else; see
[Prometheus scrape and autoscaling](#prometheus-scrape-and-autoscaling).

```bash
curl -H "Authorization: Bearer operator-secret" \
     -H "X-Durable-Workflow-Control-Plane-Version: 2" \
     http://localhost:8080/api/workflows
```

Existing deployments can keep `DW_AUTH_TOKEN`. When no role tokens
are configured, that legacy token keeps full API access. Once any role token is
configured, the legacy token is treated as an admin token and no longer grants
worker-plane access. Native requires `DW_AUTH_TOKEN` and has no role-only mode:
it refuses to start with `DW_AUTH_BACKWARD_COMPATIBLE=false`.

The native Server does not read named principal tokens. It refuses to start
when `DW_PRINCIPAL_TOKENS` (or `WORKFLOW_SERVER_PRINCIPAL_TOKENS`) is set to
anything but an empty value. For stable actor names, issue each actor its own
runtime credential with its own `subject`, as described next.

Hosts that need to provision and revoke namespace credentials without a
Server restart can enable the database-backed credential store:

```env
DW_RUNTIME_CREDENTIALS_ENABLED=true
```

Use an existing static admin token with the versioned
`/api/runtime-credentials` endpoints. `PUT /api/runtime-credentials/{id}`
accepts a caller-generated bearer token, subject, `operator` or `worker` role
(native also accepts the read-only `viewer` and the scrape-only `metrics`
roles), and required tenant namespace. Repeating an identical `PUT` is idempotent;
different attributes return `409`. The Server stores only the SHA-256 token
hash and a non-secret prefix. Rotation and revocation take effect without a
restart:

```bash
curl -X PUT http://localhost:8080/api/runtime-credentials/acme-client \
  -H "Authorization: Bearer admin-secret" \
  -H "X-Durable-Workflow-Control-Plane-Version: 2" \
  -H "Content-Type: application/json" \
  -d '{"token":"replace-with-a-long-random-token","subject":"acme:client","roles":["operator"],"tenant":"acme"}'
```

The admin surface also supports list, show,
`POST /api/runtime-credentials/{id}/rotate`, and idempotent revoke through
`DELETE /api/runtime-credentials/{id}`. Keep a static admin credential for
recovery; database credentials cannot grant the `admin` role.

### Signature Authentication

The native Server has no signature authentication. It refuses to start with
`DW_AUTH_DRIVER=signature`, and it ignores `DW_SIGNATURE_KEY` and the
role-scoped `DW_WORKER_SIGNATURE_KEY`, `DW_OPERATOR_SIGNATURE_KEY` and
`DW_ADMIN_SIGNATURE_KEY`. Use bearer tokens: the role-scoped tokens above, or
runtime credentials.

Set `DW_AUTH_DRIVER=none` to disable authentication (development only). It
admits every request as an administrator. The native 3.x release image
refuses `none`, under `DW_AUTH_DRIVER` or `WORKFLOW_SERVER_AUTH_DRIVER`,
before it opens storage or binds its port; only a native development build
accepts it.

### Custom Auth Providers

The native Server has no pluggable auth-provider class: it refuses to start
with a non-empty `DW_AUTH_PROVIDER` (the retired PHP Server's Laravel
`App\Contracts\AuthProvider` hook). Use token authentication
above, with role-scoped credentials.

### Operator UI (Waterline)

The native Server serves Waterline, the operator UI, from its own port. It is
off by default. Turn it on with one setting:

```env
DW_WATERLINE_ENABLED=true
# Optional. An absolute path with no trailing slash; not under /api or /metrics.
DW_WATERLINE_PATH=/waterline
```

While it is off, `/waterline/` answers 404 and names this setting.

Then open `https://<server>/waterline/` and sign in with a Server token. The
published `durableworkflow/server` images include the UI. A
Server built from source without it refuses to start when
`DW_WATERLINE_ENABLED` is `true`, and says that the build has no UI (see
[Building the UI into the Server](#building-the-ui-into-the-server)).

**Who can sign in.** Paste a `viewer`, `operator` or `admin` token, a runtime
credential with one of those roles, or `DW_AUTH_TOKEN`. Worker and metrics
credentials cannot sign in. A viewer session reads pages and runs workflow
queries. Repair, retry, cancel, terminate, signal, update and schedule changes
need an operator or admin role, and system writes need admin. The UI hides
controls the session cannot use, and the Server checks every request against
the same route authorization as `/api/*`. Choose "Read only for this session"
at sign-in to act as a viewer whatever the token's role. The Server exchanges the token for an
`HttpOnly` session cookie and never stores it; the browser never keeps it
either.

**Sessions.** These settings shape them. [Waterline sessions](#waterline-sessions)
describes the cookie, the session document and the API behind the UI.

| Setting | Default | Meaning |
|---------|---------|---------|
| `DW_WATERLINE_SESSION_TTL_SECONDS` | `28800` (8 hours) | A session's absolute lifetime, from 300 to 86400. |
| `DW_WATERLINE_SESSION_IDLE_SECONDS` | `1800` (30 minutes) | How long a session may go unused, from 60 up to the lifetime. |
| `DW_WATERLINE_COOKIE_SECURE` | by address | Whether the session cookie is `Secure`, so that browsers keep it only over HTTPS. Without the setting it is, except for a page on `http://localhost`. Set `false` only when browsers reach Waterline from another machine over plain HTTP. |
| `DW_WATERLINE_ENV_NAME`, `DW_WATERLINE_ENV_COLOR` | (unset) | An environment badge, such as a red `production`. |

**Use an origin of its own.** Serve Waterline on a dedicated origin (scheme,
host and port), such as `https://waterline.example.com`, not beside other web
applications. Any page served from the same origin can call
`{path}/session` with the browser's cookie and read the session's CSRF token.

**Moving from the Waterline image.** The standalone `durableworkflow/waterline`
service image is deprecated as of 3.52.1 and gets security fixes until
2027-06-30. [Moving to the Server's built-in Waterline](https://durable-workflow.com/docs/waterline-migration/)
maps every `WATERLINE_*` setting to its replacement and lists what was
dropped.

**What the UI is.** A Vue single-page app in `ui/`, compiled into the Server
binary. It is English only. It loads nothing from a CDN or any other host, so
it works on an air-gapped network, and it sends no telemetry. Saved views and
preferences stay in the browser's local storage and never hold a token.

#### What the Server serves under the path

| Request | Answer |
|---------|--------|
| `{path}` | `308` to `{path}/`. |
| `{path}/assets/*` | The build's content-hashed scripts, styles and images, with `Cache-Control: public, max-age=31536000, immutable`. A name the build does not have is `404`, never the page. |
| Other files of the build, such as `{path}/favicon.svg` | The file, with `Cache-Control: no-cache`. |
| `{path}/session`, `{path}/api/*` | [Waterline sessions](#waterline-sessions) and the cookie-authenticated API. |
| Every other `GET` or `HEAD` under `{path}/` | `index.html`, with `Cache-Control: no-store`, so the UI's own router shows the page, for example `{path}/flows/instances/{id}/runs/{runId}`. Other methods get `405`. |

When the Server starts, it rewrites every `="./` in `index.html` to
`="{path}/`. That sets the page's `dw-waterline-base` meta tag, which the UI
reads its base path from, and the script and style URLs. Scripts, styles and
SVG files of 1 KiB or more are compressed with gzip at startup and sent
compressed to browsers that accept it.

Every response under the path carries these headers, the session and API
answers included:

```text
Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'
X-Content-Type-Options: nosniff
Referrer-Policy: no-referrer
Cross-Origin-Opener-Policy: same-origin
```

The UI has no inline script or style and works under that policy. A reverse
proxy may add headers, such as `Strict-Transport-Security`, but should not
loosen the policy.

#### Behind a reverse proxy

Proxy the path through unchanged. The Server matches requests by their path
and writes `DW_WATERLINE_PATH` into the page, the asset URLs and the cookie's
`Path`, so the proxy must not strip the prefix. To serve Waterline under a
prefix, set `DW_WATERLINE_PATH` to the full public path and forward that path
as is. For example, for `https://ops.example.com/ops/waterline/`:

```env
DW_WATERLINE_ENABLED=true
DW_WATERLINE_PATH=/ops/waterline
```

```nginx
location /ops/waterline/ {
    # No URI after the address, so nginx forwards the path unchanged.
    proxy_pass http://durable-workflow-server:8080;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-Proto $scheme;
}
location = /ops/waterline {
    proxy_pass http://durable-workflow-server:8080;
}
```

With Traefik or another proxy, route the `PathPrefix(/ops/waterline)` to the
Server without a strip-prefix middleware. A rewrite such as
`proxy_pass http://server:8080/;` (with a trailing `/`) or a strip-prefix rule
breaks the UI: the browser would ask for `/ops/waterline/assets/...`, and the
Server would see `/assets/...`. Keep TLS on the proxy and leave
`DW_WATERLINE_COOKIE_SECURE` unset. The proxy does not need to forward
anything under `/api` for the UI, which calls only `{path}/session` and
`{path}/api/*`.

#### Building the UI into the Server

The UI is compiled into the binary when `DW_WATERLINE_UI_DIST` names a built
`ui/dist` while Cargo builds the Server. A plain `cargo build` needs no Node
and embeds no UI.

```bash
(cd ui && npm ci --ignore-scripts && npm run build)
DW_WATERLINE_UI_DIST=ui/dist cargo build --release --locked
```

A relative path is read from the repository root. The build fails if the
directory has no Waterline `index.html`. `Dockerfile.native` builds the UI in a
Node stage pinned to the version in `ui/.node-version` and embeds it, so
`docker build -f Dockerfile.native .` always produces a Server with the UI.
The native release runs the UI's checks (typecheck, lint, license allowlist,
CSP scan and unit tests) on the release tag before either architecture's image
builds, and its image smoke test requires each image to serve the UI.

Embedding the UI adds about 284 KiB (290,592 bytes, 0.3%) to the linux/amd64
release binary: 101,033,856 bytes with it and 100,743,264 bytes without it.
That is the 267 KiB of `ui/dist` plus its file table. The gzip copies made at
startup take about 96 KiB of memory while Waterline is enabled. The Waterline
UI workflow reports both sizes for every change to the UI or its embedding.

### Waterline sessions

These are the sign-in sessions and the cookie-authenticated API that the
[operator UI](#operator-ui-waterline) uses, under `DW_WATERLINE_PATH`. As
that section says, serve Waterline on an origin of its own: the session cookie
is `HttpOnly` and the API needs the CSRF token, but any page served from the
same origin can call `{path}/session` with the browser's cookie and read the
session document, including that token.

While `DW_WATERLINE_ENABLED` is off, nothing under the path exists: those
requests are ordinary unknown `/api`-style routes. With it on:

| Request | Answer |
|---------|--------|
| `POST {path}/session` | Signs in. The JSON body is `{"token":"..."}`, optionally with `"namespace":"..."` and `"access":"read"`. Returns `201`, the session document and the session cookie. |
| `GET {path}/session` | The session document, or `401` with `reason: "session_required"`. |
| `DELETE {path}/session` | Signs out. Returns `204` and clears the cookie, also when there is no live session. |
| `{path}/api/*` | The same handler as `/api/*`, authenticated by the session cookie. |
| `GET {path}/` and other UI paths | The UI; see [what the Server serves under the path](#what-the-server-serves-under-the-path). |

Sign in with a `viewer`, `operator` or `admin` token, a runtime credential with
one of those roles, or `DW_AUTH_TOKEN`. Worker and metrics credentials cannot
sign in. An unknown token gets `401` with `reason: "unauthorized"`. A worker
or metrics token gets `403` with `reason: "role_not_permitted_for_ui"`; it
counts as a failed sign-in too.

Sign-ins are limited per node and per client IP address, in 5-minute windows
kept in memory; a success does not reset the count of failures. The Server
sees the address that connected to it, so every browser behind one reverse
proxy shares a limit.

- After 10 failed sign-ins in a window, each further failed attempt waits a
  second and gets `429` with `reason: "too_many_sign_in_attempts"` and
  `Retry-After`. A valid token still signs in, so a client cannot lock out
  others behind the same address.
- After 20 successful sign-ins in a window, further sign-ins get `429` with
  `reason: "too_many_sign_ins"` until the window ends.

The token is never
logged, stored or returned. `"access":"read"` signs in as a `viewer` whatever
the token's own role is.

`namespace` is the namespace the session acts in when a request names none.
It defaults to a runtime credential's tenant, else `default`. A namespace
outside a tenant-bound credential's tenant gets `403` with
`reason: "namespace_not_permitted"`, and one that is not registered gets `404`
with `reason: "namespace_not_found"`.

The session document has this shape:

```json
{
  "principal": {"subject": "role:operator", "roles": ["operator"], "tenant": null, "method": "token"},
  "session": {"access": "write", "created_at": "2026-12-11T09:00:00.000Z",
              "expires_at": "2026-12-11T17:00:00.000Z", "idle_expires_at": "2026-12-11T09:30:00.000Z",
              "idle_timeout_seconds": 1800},
  "csrf_token": "...",
  "namespace": {"current": "default", "fixed": false},
  "capabilities": {"read_workflows": true, "query": true, "write_workflows": true,
                   "read_system_health": true, "read_dashboard": true, "read_workers": true,
                   "manage_schedules": true, "pause_activity_dispatch": true,
                   "read_service_catalog": true, "read_version_usage": true, "admin": false},
  "server": {"version": "3.58.0", "build": "release"},
  "ui": {"base_path": "/waterline", "api_base_path": "/waterline/api", "csrf_header": "X-DW-CSRF-Token",
         "environment": {"name": "production", "color": "red"}}
}
```

Each capability is the answer the role checks give for that kind of request
in the current namespace. `namespace.fixed` is `true` for a runtime credential
bound to one tenant. `server.build` is `release` for a published image.
`ui.environment` is the badge set by `DW_WATERLINE_ENV_NAME` and
`DW_WATERLINE_ENV_COLOR` (`blue`, `green`, `orange`, `purple`, `red`, `yellow`
or `neutral`, the default), or `null`. Waterline's own `WATERLINE_ENV_NAME`
and `WATERLINE_ENV_COLOR` are still read when the `DW_` names are unset, with
a deprecation warning.

The cookie is `__Secure-dw_waterline_session`, with `HttpOnly`,
`SameSite=Strict`, `Path={path}` and `Secure`. Browsers accept a `__Secure-`
cookie only when it was set over HTTPS with `Secure`, so a sibling site
cannot plant one.

On `http://localhost`, or another loopback address, the cookie is
`dw_waterline_session`, without `Secure`, because Safari doesn't keep a
`Secure` cookie there. The Server recognizes such a page by the
`X-DW-Page-Origin` header, which the UI sends with every request, and by
`Origin`; without either, by `Host`. From any other page it ignores that cookie.
The scheme and host that a proxy reports don't matter.

A sign-in from a page on plain HTTP and another host is refused with `400` and
`reason: "https_required"`, because the browser wouldn't keep the cookie. Use
HTTPS. `DW_WATERLINE_COOKIE_SECURE=false` allows it, and then every page gets the
cookie without `Secure`, and others on the network can read the token and the
session. `true` makes the cookie `Secure` on `http://localhost` too.

A request that carries the session cookie more than once is refused with `400` and
`reason: "multiple_session_cookies"`.
Its value is 256 random bits. The database stores only the value's SHA-256
hash in `dw_waterline_sessions`, with the role, the subject and the session's
times, so a copy of the database cannot be used to sign in. Signing in again
from the same browser issues a new id and ends the old session.

A session ends at whichever comes first:

- `DW_WATERLINE_SESSION_TTL_SECONDS` after sign-in (default 28800, from 300 to
  86400).
- `DW_WATERLINE_SESSION_IDLE_SECONDS` without a request (default 1800 or the
  lifetime, whichever is shorter, from 60 up to the lifetime).
- Sign-out.
- A change to the credential that signed in: a new value for its role token, a
  rotated, revoked or expired runtime credential, or a new `DW_AUTH_TOKEN`,
  which ends every session.

The maintenance loop deletes ended sessions once a minute. At most 50 sessions
are kept per token: everyone who signs in with the same shared role token
shares that cap, and signing in past it ends that token's oldest sessions
first. Give each person their own runtime credential when sessions should not
compete.

Requests on `{path}/api/*` pass the same role, tenant, namespace,
control-plane version and admission checks as `/api/*`, using the session's
principal. Send `X-Durable-Workflow-Control-Plane-Version` as on `/api/*`.
A request without `X-Namespace` (or a `namespace` query parameter) acts in the
session's namespace; a tenant-bound credential is refused any other. Every request other than `GET`, `HEAD` and `OPTIONS`, and
`DELETE {path}/session`, must send the session's `csrf_token` in
`X-DW-CSRF-Token`, or it is refused with `403` and
`reason: "csrf_token_mismatch"`. A browser request marked
`Sec-Fetch-Site` other than `same-origin` that signs in or changes anything is
refused with `403` and `reason: "cross_site_request"`. Sign-in accepts only
`application/json`.

The cookie mount refuses an `Authorization` header with `400` and
`reason: "authorization_header_not_accepted"`, so a request never carries two
credentials. Send bearer tokens to `/api/*`, which never reads the cookie and
is unchanged. The mount does not serve the worker protocol:
`{path}/api/worker/*` is `404`.

## Deployment

### Docker

Use the [published Native image](#official-image--sqlite) or build Native
from a checkout with `Dockerfile.native`. Supply deployment credentials through
runtime environment variables or secrets. The SQLite quickstart above also
works with the image built below.

```bash
docker build -f Dockerfile.native -t durable-workflow-server:native-local .
export DW_SERVER_IMAGE=durable-workflow-server:native-local
```

#### Retired PHP Server

PHP Server 2.x is retired. Use the
[retirement and recovery notice](security/retired-php-server-2026-11-13.md)
to recover an existing PHP Server deployment and the
[upgrade guide](upgrading.md#from-the-php-server) to move its database to
native.

#### Native long-poll capacity

Empty workflow, activity and query-task long polls can be capped per node
([#982](https://github.com/durable-workflow/server/issues/982)). Native waits
are not processes: a held poll is a parked task on one async runtime, so the
caps bound how many idle polls hold connections and probe the database, not
how many request workers are busy.

- `DW_WORKER_LONG_POLL_MAX_CONCURRENT` caps held workflow and activity waits
  (including workflow polls that also take update-validation tasks), and
  `DW_QUERY_TASK_POLL_MAX_CONCURRENT` caps held query-task and
  update-validation waits. Each cap covers the whole node, across namespaces.
  A numeric value, floored at zero, is the cap; zero refuses every wait; unset or not numeric leaves the budget
  unbounded, which is native's default.
- A poll probes for work first. Only a poll that found nothing and would wait
  takes a slot, and it keeps the slot until it answers. A poll that cannot
  take one answers at once with a typed `429 long_poll_capacity_exhausted`
  response (`Retry-After: 1`, `retryable: true`,
  `retry_after_seconds: 1`, `wait_pool` `worker` or `query-task`), which
  supported SDK workers treat as transient and retry after backing off. A poll
  with `timeout_seconds: 0` never needs a slot. A slot is released when the
  poll answers, fails or its client disconnects.
- `DW_WORKER_LONG_POLL_RESERVED_HTTP_WORKERS` reserves database connections.
  A native node opens four database connections on MySQL, PostgreSQL and file
  SQLite: a request pool of three, which health, readiness, admin and every
  other request share, and one connection of its own for the maintenance loop
  (timers, schedules, repair, retention and the task-offer key window), so
  maintenance never borrows a request connection
  ([#1355](https://github.com/durable-workflow/server/issues/1355)). With a
  positive value, every poll probe takes one of `request pool size - reserved`
  probe permits (at least one) and returns it before waiting, so polls never
  occupy the reserved connections. Unset or zero, probes take no permit.
- Whatever the setting, a node-wide budget covers this held-poll work, so it
  never occupies the request pool's last connection, which producers and
  registrations keep. Its reads take at most the request pool size minus two
  connections (at least one); the one transaction holding the transition
  queue takes one more, so it never waits behind those reads:
  - a held workflow or activity poll's admission and replay reads, its
    probes' lock-free reads (one connection per probe, returned before it
    claims or waits), its claim transactions and, for a workflow poll, its
    abandoned-lease recovery reads;
  - a held query-task poll's admission reads, readiness reads (registration
    proof, superseded request, ready query keys and the leased-hold snapshot)
    and fence reads;
  - a workflow poll that also takes update-validation tasks: its admission
    reads, fence reads and each probe's transaction;
  - every held poll's cross-kind wake reads.

  A budgeted transaction takes its turn on the transition queue before its
  budget connection. A held poll's claim stops waiting for its turn two
  seconds after the poll's own deadline, so no lease is committed for an
  answer nobody reads, but never before the five-second acquisition
  deadline. After its first probe, a held poll waits for a read slot until
  its own deadline, however long that is: it never fails for a slot wait
  longer than the five-second acquisition deadline while it has time left
  ([#1372](https://github.com/durable-workflow/server/issues/1372)). If no
  slot is free by its deadline it answers as at its deadline (`empty`)
  instead of waiting for other polls' reads past it.
  Other work stays outside the budget and competes for
  the last connection: ordinary requests, query-task claims and the shared
  answers of duplicate query polls, recording an empty or stale poll answer,
  workflow lease recovery transactions, and polls carried by a task
  completion
  ([#1204](https://github.com/durable-workflow/server/issues/1204),
  [#1355](https://github.com/durable-workflow/server/issues/1355)).
- A transition waits its turn on the transition queue for up to 30 seconds,
  longer than the pool's five-second acquisition deadline, so a transition
  ahead that is waiting out a database stall (an HA failover) is waited for.
  Running out of that wait answers `503 storage_unavailable`, logged as
  `transition_queue_timeout`; a pool with no free connection once it is the
  transition's turn is still `pool_timeout`. A producer or registration can
  therefore take about 35 seconds before it answers during a stall: give
  clients an HTTP timeout above that.
- A transition that holds its turn for a second or longer is logged as
  `{"event":"runtime_transition_held",...}`. `held_ms` is the whole time,
  `begin_ms` the time its transaction took to begin, and `operation` the place
  in the Server's source that asked for the turn. On SQLite, `commit_ms` is the
  part spent in the commit, which waits for the disk. MySQL, MariaDB and
  PostgreSQL pass the turn on before the commit, so it isn't counted there.
- With SQLite, the running Server keeps SQLite's temporary data in memory and
  creates no files for it in `/var/tmp` or `/tmp`. Schema upgrades sort more
  data and may still use such files
  ([#2102](https://github.com/durable-workflow/server/issues/2102)).
- A connection idle for a second or more is pinged before checkout for at
  most one second. One the database has not answered by then is handed out,
  so the request waits on its own statements instead of the stall counting
  against the acquisition deadline. Such a connection must then receive a
  reply within 45 seconds; otherwise its statement fails
  (`503 storage_unavailable`, `database_io`) and the connection is discarded,
  so a database that went silent without resetting its connections (common
  in an HA failover) holds a request for at most about 46 seconds
  ([#1355](https://github.com/durable-workflow/server/issues/1355)).
- Every statement on a MySQL, MariaDB or PostgreSQL runtime connection (the
  request pool and the maintenance connection) must receive each reply
  within 45 seconds, and a connection returning to the pool must receive
  each reply of its session reset and release ping within 5 seconds (the
  acquisition deadline; MySQL's session reset already has the same
  deadline). Otherwise the statement fails with `503 storage_unavailable`
  (`database_io`), or the release ends, and the connection is discarded, so
  a silent database is noticed on each reply instead of when the operating
  system gives up on the peer
  ([#1368](https://github.com/durable-workflow/server/issues/1368)). A
  release that holds a held poll's budget slot frees it within about 5
  seconds of reset plus 5 seconds of release ping, well within the 30-second
  transition queue deadline. Socket flushes for statement writes and release
  commands share the same bound (45 seconds for statements, 5 seconds for
  release), so a large send to a peer that has stopped reading also fails
  within the bound and discards the connection
  ([#1385](https://github.com/durable-workflow/server/issues/1385)).
  A healthy server always replies sooner: PostgreSQL ends every statement
  on these connections after 30 seconds (`statement_timeout`, first-start
  migrations included), and MySQL and MariaDB refuse lock waits after 5
  seconds (`lock_wait_timeout`, `innodb_lock_wait_timeout`). On MySQL and
  MariaDB, which have no statement time limit, a namespace delete and the
  per-run retention prune (statements with no row bound) run without the
  reply bound; on PostgreSQL `statement_timeout` still bounds them. Other
  long statements on MySQL, such as operator aggregates over very large
  namespaces, now fail after 45 seconds of silence, as PostgreSQL already
  fails them after 30. Schema bootstrap and upgrade connections opened
  outside the pools keep no reply bound.
- The per-namespace variants, `DW_WORKER_LONG_POLL_MAX_CONCURRENT_PER_NAMESPACE`
  and `DW_QUERY_TASK_POLL_MAX_CONCURRENT_PER_NAMESPACE`, are still ignored by
  native.

There is no shared lock directory: each native process enforces its own
caps, so `DW_POLLING_CACHE_PATH` is not needed.

Across Compose, plain Docker, and Kubernetes, the supported bootstrap contract
is the same: on MySQL, MariaDB or PostgreSQL, run the image's
`schema-bootstrap` command once before starting the API replicas (SQLite
creates its schema on first start). A single Server also creates it itself when
it starts on an empty database. A replica never upgrades an existing schema on
start. `/api/health` is a liveness check; `/api/ready` is the
readiness check to gate workers and load balancers. It checks the database,
the native schema and the in-process maintenance loop.

### Published Server images

Native is the supported Server runtime. Its release workflow publishes exact
multi-architecture images to Docker Hub (`durableworkflow/server`) and
GitHub Container Registry (`ghcr.io/durable-workflow/server`). Use the
published release and verify its image digest before upgrading a deployment.
See the [Native release promotion runbook](native-release-promotion.md).

PHP Server 2.11.8 is the final PHP Server release. Its images and tags remain
published only for migration and verification. Review the
[PHP retirement and security notice](security/retired-php-server-2026-11-13.md)
and rehearse the migration on a restored database copy.
See [From the PHP Server](upgrading.md#from-the-php-server).

The checked-in Helm chart selects its Native image and chart version separately
in `resources/release/source-release.json`. Run
`node scripts/ci/sync-source-release.mjs --check` to verify the generated
version references.

### Native image SBOMs

Each native Server release publishes an SPDX 2.3 software bill of materials
for each platform, `linux/amd64` and `linux/arm64`. The release workflow
generates it with Syft from the platform digest that passed the release smoke
test. It then attests both documents to the multi-arch image index in Docker
Hub and GHCR, alongside the build provenance. The GitHub Release verifies
those attestations before it is created and attaches the verified documents
as `server-linux-amd64.spdx.json` and `server-linux-arm64.spdx.json`.
Releases built before this, including 3.28.0 and 3.29.0, have no SBOM.

Verify the attestations and extract a platform's document with the GitHub CLI:

```bash
SERVER_VERSION=3.30.0
IMAGE=ghcr.io/durable-workflow/server   # or durableworkflow/server
gh attestation verify "oci://$IMAGE:$SERVER_VERSION" \
  --repo durable-workflow/server \
  --signer-workflow github.com/durable-workflow/server/.github/workflows/native-release.yml \
  --source-ref "refs/tags/$SERVER_VERSION" \
  --predicate-type https://spdx.dev/Document/v2.3 \
  --format json \
  --jq '.[].verificationResult.statement.predicate
        | select(.name == "durable-workflow-server-linux-amd64")' > server-linux-amd64.spdx.json
```

The command fails unless an attestation signed by the release workflow from
that tag verifies. The attestations are also stored in each registry as
referrers of the index, so `--bundle-from-oci` reads them from the registry
instead of from GitHub. Download the same documents from the Release with
`gh release download "$SERVER_VERSION" --repo durable-workflow/server --pattern '*.spdx.json'`.

The SBOM lists the operating-system packages in the image, the Server
binary's Rust crates, which the build records in the binary with
cargo-auditable, and the production npm packages of the embedded Waterline UI,
such as vue and vue-router. The binary embeds the built UI, so the image also
carries those packages' `package.json` and license files from
`ui/package-lock.json` under `/usr/share/doc/durable-workflow-server/waterline-ui/`,
where Syft and other image scanners read them. The release checks that the
document lists the UI's direct dependencies at their locked versions.

### Kubernetes

The published Helm chart in [`k8s/helm/durable-workflow/`](../k8s/helm/durable-workflow/)
is the supported Kubernetes path. Chart 6 runs only the native Server: API
replicas with in-process maintenance, an explicit schema-upgrade hook, and
`/api/ready` readiness. Use Helm values for environment-specific names,
images, registry secrets and scaling policy, and pin the exact Docker Hub or
GHCR tag or digest you intend to run. See
[`helm-validation.md`](helm-validation.md) for the Helm contract and
validation harness, and [`k8s/helm/durable-workflow/docs/UPGRADING.md`](../k8s/helm/durable-workflow/docs/UPGRADING.md)
for chart upgrade steps, including moving a PHP 2.x release to native with
chart 5.x first.

The chart does not configure the external database.
`externalDatabase.connection: mariadb` needs no `max_allowed_packet` change for
native Servers that include
[#1234](https://github.com/durable-workflow/server/issues/1234): MariaDB's
16 MiB default holds every admitted workflow-task completion (see the
`limits.max_workflow_task_completion_bytes` notes under [System](#system)). Native Server 3.13.0 and
earlier, packaged by Chart 3.1.0 and earlier, store the whole completion in one
row; on MariaDB, raise `max_allowed_packet` to at least 64 MiB for those
releases or completions over about 16 MiB fail with a retried
`503 storage_unavailable`. On any MySQL-family database, keep
`max_allowed_packet` at least four times `DW_MAX_PAYLOAD_BYTES`.

### Invocable carriers

The Native Server sends service calls whose operation is bound to an
invocable carrier (`handler_binding_kind: invocable_http`) only to carriers
the operator lists in the file named by `DW_INVOCABLE_CARRIERS_PATH`.
Workflow input never supplies an endpoint: a binding selects a configured
carrier by name (`carrier`), or by an endpoint string equal to a carrier's
name or exact URL, and the carrier must list the call's target namespace.

```json
{
  "schema": "durable-workflow.invocable-carriers.config",
  "version": 1,
  "auth_refs": {
    "billing-token": {"type": "env", "env": "DW_BILLING_CARRIER_TOKEN"}
  },
  "carriers": {
    "billing-http": {
      "type": "invocable_http",
      "url": "https://carrier.example.com/run",
      "namespaces": ["billing"],
      "auth_ref": "billing-token",
      "timeout_seconds": 30,
      "retry_policy": {"max_attempts": 3, "backoff_seconds": [1, 5]}
    }
  }
}
```

- **Targets.** The `url` is absolute `https` without user info or a
  fragment. Plain `http` is accepted only for a loopback host (`127.0.0.1`,
  `[::1]` or `localhost`) with `allow_private_targets: true`, and a carrier
  may omit `auth_ref` only for such a host. A carrier that uses either
  exemption must resolve to loopback addresses only. Every resolved address is checked after DNS
  resolution and again on each redirect hop. Private, loopback, shared
  (`100.64.0.0/10`) and unique-local addresses are refused unless the
  carrier sets `allow_private_targets: true`. Link-local, cloud metadata,
  unspecified, documentation, reserved, multicast and broadcast addresses
  are always refused, also inside IPv6 forms that embed an IPv4 address.
  A name with any refused address is refused whole. Redirects are refused unless
  `max_redirects` (0 to 5) allows a `307` or `308` to the same origin.
- **Limits.** `timeout_seconds` (1 to 900, default 30) bounds each delivery
  and `connect_timeout_seconds` (default 5) each connection.
  `max_request_bytes` and `max_response_bytes` (default 4 MiB, up to
  64 MiB) bound the bodies; a larger response is not read past the limit.
  `max_concurrent_deliveries` bounds a node's open deliveries: at the top
  level (default 32) across all carriers, and on a carrier (default 8, at
  most the top-level value) for that carrier alone, so one slow carrier
  cannot hold every slot. A call waiting for a slot holds no lease. A
  succeeded result larger than `DW_MAX_PAYLOAD_BYTES` once decoded fails
  the call as `invocable_carrier_result_too_large`.
- **TLS.** Certificates are verified against the bundled Mozilla roots, or
  only against `ca_bundle_path` when it is set. Verification cannot be
  turned off.
- **Secrets.** `auth_refs` entries are `env` or `token_file` (a bearer
  token, the file re-read for each delivery), or `hmac_sha256` (`env` or
  `path`, optional `key_id`), which signs `timestamp.body` into
  `X-Durable-Workflow-Signature: v1=<hex>`. The signature covers only the
  timestamp and the body, so a receiver must refuse a timestamp outside a
  short window and take the idempotency key from the body's
  `task.idempotency_key`, not from a header. Secret values are never logged,
  recorded on the call or exposed in metrics.
- **Delivery.** At least once: the request is sent after the admitting
  transaction commits, and every delivery of a call, including a re-send
  after a node restart, carries the same `Idempotency-Key` and
  `task.idempotency_key`. Transport retries follow `retry_policy` and stop
  before the call's deadline. The carrier's result envelope completes or
  fails the call; a transport failure fails it with a typed
  `invocable_carrier_*` reason. A dispatch whose carrier is no longer in the
  file, or no longer lists the call's namespace, is left alone and logged
  once per node (`invocable_carrier_dispatch_left_alone`) until the call's
  deadline.
- **Observability.** `dw_invocable_carrier_deliveries_total{carrier,result}`
  on `GET /metrics`, and one `invocable_carrier_dispatch` JSON line on
  stderr per dispatch, without URLs, headers, bodies or secrets.

An invalid file refuses startup with a message naming the carrier and the
rule. This is separate from `worker_protocol.invocable_carrier_contract`,
the PHP Server's external-executor mapping, which Native does not publish.
The full design is in `docs/design/native-authored-service-calls.md`,
"Slice 4".

### Configuration

#### Database TLS

Set `DB_SSLMODE` on every Server process: the API replicas and the schema
commands (`schema-bootstrap`, `schema-upgrade`, `schema-check`). `DB_SSL_MODE` remains an accepted alias. PostgreSQL defaults to
`prefer`; MySQL/MariaDB retain their existing connection defaults when no mode
is set. These defaults do not guarantee an authenticated encrypted connection.

| Mode | PostgreSQL | MySQL / MariaDB |
| --- | --- | --- |
| `disable` | No TLS. | No TLS; conflicting TLS options are refused. |
| `allow`, `prefer` | Opportunistic TLS, with no encryption/identity guarantee. | Refused; select an explicit supported mode. |
| `require` | Encryption required. | Encryption required. |
| `verify-ca` | Encryption and a trusted certificate chain required. | Refused: chain-only verification without hostname verification is not offered. |
| `verify-full` | Encryption, trusted chain and matching hostname required. | Encryption, trusted chain and matching hostname required. |

For certificate verification, set `DB_SSLROOTCERT` to a readable CA bundle file
inside each container. `DB_SSL_ROOT_CERT` is an alias. The existing
`MYSQL_ATTR_SSL_CA` can supply the CA for an explicit MySQL/MariaDB
`verify-full` connection. Conflicting canonical/alias/URL settings refuse
startup rather than silently change the requested mode or CA. Required TLS
uses an explicit TCP hostname; Unix socket connections are refused.

```bash
DB_CONNECTION=pgsql
DB_HOST=database.example.com
DB_SSLMODE=verify-full
DB_SSLROOTCERT=/run/database-ca/ca.pem
```

Use the certificate's DNS hostname, not a substituted IP or unrelated alias.
With Helm, set `externalDatabase.sslMode: verify-full` and
`externalDatabase.tls.existingSecret` / `caKey`; the chart mounts the CA into
the Server pods and the schema-upgrade hook. Create that Secret before
installing or upgrading because the hook runs before chart-managed ordinary
resources.

`/api/ready` reports `checks.database.tls` only after its connection succeeds.
`encrypted`, `ca_verified` and `hostname_verified` describe the guarantee
enforced by the selected driver mode. Opportunistic or unconfigured TLS is
reported as unknown, not verified. `require` guarantees encryption, not server
identity. Invalid configuration reports `database_tls_configuration_invalid`;
a failed required connection reports `database_tls_connection_failed` and
returns 503. The report covers the Server's connection to its configured endpoint. If that endpoint
is a pooler, qualify and configure its separate database connection too; a
backend `pg_stat_ssl` result does not prove the client-to-pooler leg.

#### PostgreSQL connection pooling

Each PostgreSQL pool connection keeps up to
`DW_NATIVE_DB_STATEMENT_CACHE_CAPACITY` server-side prepared statements (see
the [prepared-statement cache](database.md#prepared-statements)).
Direct connections and session pooling keep those statements on one database
session. Transaction and statement pooling are not qualified for the native
Server. Qualify the exact published image, pooler version, authentication,
schema and TLS settings used by your deployment before routing production
traffic through a pooler.

`/api/ready` executes a bound read on the primary database connection and
reports `checks.database.check_scope=bound_read_query`. A failed query reports
`database_query_failed`, or `backend_unavailable` when the backend is known to
be unavailable. This remains a read probe: `write_capacity_verified=false`.
Use an actual workflow canary to verify writes and the complete worker path.
The runtime's lightweight bootstrap guard remains connection-only.

Workflow runtime tuning uses `DW_*` environment variables. The environment
compatibility catalog in `resources/server-environment-contract.json` records
the setting names, defaults, and legacy aliases. Native startup audits
these settings and identifies any values it cannot honor. Use the Native
configuration and database settings described in this reference when
provisioning a new Server.

Rules — every `DW_*` name is stable across minor versions. Additions are
fine; renames require a major bump with the old name alias-honored for
one major. Set `DW_ENV_AUDIT_STRICT=1` to fail container boot when the
audit finds drift.

Admission policy values must be JSON objects. The queue admission, namespace
request, namespace durable-state and external-payload namespace maps reject
malformed JSON, arrays, scalars and explicit `null` at startup, regardless of `DW_ENV_AUDIT_STRICT`. An omitted setting or
`{}` retains its empty-map default. A supplied `DW_*` value takes precedence
over its legacy alias even when it is invalid; an invalid primary does not
silently select the legacy policy. The error names the selected variable
without printing its value. Correct that variable and restart every replica
that uses it.

#### Environment variable reference

Native startup audits every `DW_*` setting in the environment compatibility
catalog and gives each one of three dispositions:

- **Honored:** native reads the setting. The tables below give its native
  meaning.
- **Refused unless default:** native refuses to start unless the setting is
  unset or keeps the listed value. The startup error names the setting, the
  accepted value and the reason. See
  [settings native refuses](#settings-native-refuses).
- **Ignored:** native accepts any value and changes nothing. See
  [settings native ignores](#settings-native-ignores).

Native reads its environment once, at startup. To change a setting, restart or
replace every Server process that uses it.

| `DW_*` name | Default | Description |
| --- | --- | --- |
| `DW_OBSERVABILITY_CONTEXT_ENABLED` | `false` | `true` or `1` accepts a caller's W3C `traceparent` on workflow start, signal, update and cancellation, delivers it on opted-in workflow and activity polls, and advertises `worker_protocol.server_capabilities.observability_context`. Any other value leaves it off. See [native trace origins](observability-context.md#native-trace-origins-and-command-links). |
| `DW_ACTIVITY_FAILURE_CAUSES_ENABLED` | `false` | Admit a v1 `failure.causes` list on remote activity failure reports and advertise `worker_protocol.server_capabilities.activity_failure_cause_chain` in cluster discovery and registration responses. Accepts `true`, `false`, `1` or `0`; other values refuse startup. Turning it off later keeps retained lists and their reader restriction. See [Remote activity failure causes](contracts/activity-failure-cause-chain.md#discovery-and-rollout). |
| `DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED` | `false` | Send activity `task.arguments` as an Avro JSON envelope to a worker that registered `avro_json_activity_arguments_v2` or `avro_json_activity_arguments_v1` and polls with its `registration_token`, falling back to the binary envelope on any bound or authority mismatch. Accepts `true`, `false`, `1` or `0`; other values refuse startup. See the [activity-poll contract](contracts/avro-json-activity-poll.md). |
| `DW_AVRO_JSON_SIGNAL_INPUT_ENABLED` | `false` | Accept an Avro JSON `input` envelope on the keyed current-run signal route and advertise `capabilities.avro_json_signal_input_v1` in cluster discovery. Accepts `true`, `false`, `1` or `0`; other values refuse startup. See [Avro JSON signal input](#avro-json-signal-input). |
| `DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED` | `false` | Accept an Avro JSON `input` envelope on the selected-run signal route, `POST /api/workflows/{id}/runs/{runId}/signal/{name}`, and advertise `capabilities.avro_json_selected_run_signal_input_v1` in cluster discovery. Independent of the keyed switch. Accepts `true`, `false`, `1` or `0`; other values refuse startup. See [Avro JSON signal input](#avro-json-signal-input). |
| `DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED` | `false` | Accept an Avro JSON `input` envelope on `POST /api/workflows/{id}/message-streams/{stream}/messages` and advertise `capabilities.avro_json_message_stream_input_v1` in cluster discovery. Independent of the other Avro JSON switches. Accepts `true`, `false`, `1` or `0`; other values refuse startup. See [Avro JSON message-stream input](#avro-json-message-stream-input). |
| `DW_AVRO_JSON_UPDATE_INPUT_ENABLED` | `false` | Accept an Avro JSON `input` envelope on both update routes, `POST /api/workflows/{id}/update/{name}` and `POST /api/workflows/{id}/runs/{runId}/update/{name}`, and advertise `capabilities.avro_json_update_input_v1` in cluster discovery. Independent of the signal switches. Accepts `true`, `false`, `1` or `0`; other values refuse startup. See [Avro JSON update input](#avro-json-update-input). |
| `DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED` | `false` | Accept an Avro JSON `signal_input` envelope on `POST /api/workflows/{id}/signal-with-start/{name}` and advertise `capabilities.avro_json_signal_with_start_input_v1` in cluster discovery. The start `input` stays binary. Independent of the other signal switches. Accepts `true`, `false`, `1` or `0`; other values refuse startup. See [Avro JSON signal input](#avro-json-signal-input). |
| `DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED` | `false` | Accept an Avro JSON envelope in the activity completion `result`, the activity failure's `failure.details` and the activity heartbeat `details`, and advertise `capabilities.avro_json_activity_worker_input_v1` in cluster discovery. Stored payloads stay binary. Independent of the other Avro JSON switches. Accepts `true`, `false`, `1` or `0`; other values refuse startup. See [Avro JSON activity-worker input](#avro-json-activity-worker-input). |
| `DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED` | `false` | Accept an Avro JSON envelope in every payload member a workflow worker writes: workflow-task completion and checkpoint commands, the activity continuation's result and commands, and the query completion's `result_envelope`. Advertise `capabilities.avro_json_workflow_worker_input_v1` in cluster discovery. Stored payloads stay binary. Independent of the other Avro JSON switches. Accepts `true`, `false`, `1` or `0`; other values refuse startup. See [Avro JSON workflow-worker input](#avro-json-workflow-worker-input). |
| `DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED` | `false` | Send every payload of a workflow-task response as Avro JSON to a worker that registered `avro_json_workflow_task_responses_v2` or `avro_json_workflow_task_responses_v1` and sends its `registration_token`, falling back to binary for the whole response on any authority, payload or bound mismatch. History pages over the response bound are shortened instead. Requires `DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED`. Accepts `true`, `false`, `1` or `0`; other values, or `true` without workflow-worker input, refuse startup. See [Avro JSON workflow-task responses](#avro-json-workflow-task-responses). |
| `DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED` | `false` | Serve activity workers registered with `avro_json_strict_v1` without ever sending them binary Avro. Requires `DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED` and `DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED`. Accepts `true`, `false`, `1` or `0`; other values, or the switch on without both of those, refuse startup. See [Strict Avro JSON activity workers](#strict-avro-json-activity-workers). |
| `DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED` | `false` | Serve workflow workers registered with `avro_json_strict_v1` and `avro_json_workflow_task_responses_v2` (or `_v1`) without ever sending them binary Avro; tasks they cannot read are marked and left to binary-capable workers. Requires `DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED` and `DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED`. Accepts `true`, `false`, `1` or `0`; other values, or the switch on without both of those, refuse startup. See [Strict Avro JSON workflow workers](#strict-avro-json-workflow-workers). |
| `DW_EXTERNAL_PAYLOAD_COMPLETION_MAX_BYTES` | (unset) | Distinct bytes permitted across immutable upload slots in one leased completion; defaults to `DW_EXTERNAL_PAYLOAD_MAX_BYTES`. |
| `DW_BIND_ADDRESS` | `127.0.0.1:8080` (the native image sets `0.0.0.0:8080`) | Address and port the native HTTP server listens on. |
| `DW_WORKFLOW_TURN_ENROLLMENT` | `false` | Admit new runs using logical workflow turns and let operators stage and activate workflow patches. Accepts `true`, `false`, `1` or `0`; other values refuse startup. See [staged workflow patches](workflow-tasks.md#staged-patches). |
| `DW_GROUPED_WORKFLOW_TURN_INPUT_AUTHORING` | `false` | Let tracked claims author grouped workflow-turn inputs. Requires `DW_WORKFLOW_TURN_ENROLLMENT`. Accepts `true`, `false`, `1` or `0`; other values, or the setting on without enrollment, refuse startup. |
| `DW_ORDERED_CONDITION_WAIT_AUTHORING` | (unset) | `1` or `true` lets new workflow leases open timed waits with durable input ordering. Enable only after every Server that can process the database understands ordered waits. See [rolling out durable input ordering](workflow-tasks.md#ordered-waits). |
| `DW_V2_WORKFLOW_TASK_LOST_LEASE_ATTENTION_THRESHOLD` | `3` | Lost leases after which an open workflow task is flagged for attention in task diagnostics and the workflow list. A value that is not a positive integer uses the default. |
| `DW_SERVER_ID` | the host name | Identifier for this Server process, reported as `server_id` in cluster discovery. |
| `DW_SERVER_KEY` | (unset) | Key that signs schedule list continuation tokens. Unset, native uses `APP_KEY`, then `DW_AUTH_TOKEN`, so tokens stay valid across restarts. Give every replica the same value. |
| `DW_AUTH_DRIVER` | `token` | `token`, the only driver a release image accepts. `none` admits every request as an administrator and only a development build accepts it. Any other value, including `signature`, refuses startup. |
| `DW_AUTH_TOKEN` | (required) | Shared bearer token. Native refuses to start without it. With no role token set it has full access; once a role token is set it acts as an admin token and no longer reaches the worker plane. |
| `DW_WORKER_TOKEN` | (unset) | Bearer token for worker registration, deregistration, polling, heartbeat, and completion. |
| `DW_OPERATOR_TOKEN` | (unset) | Bearer token for the operator control plane and diagnostic worker registration; polling remains worker-only. |
| `DW_ADMIN_TOKEN` | (unset) | Bearer token for the admin control plane and diagnostic worker registration; polling remains worker-only. |
| `DW_METRICS_TOKEN` | (unset) | Scrape-only bearer token for `GET /metrics` in any namespace; reaches no other route and must differ from every other token. |
| `DW_VIEWER_TOKEN` | (unset) | Bearer token for the read-only `viewer` role: operator reads, `GET /api/system/*`, cluster discovery and workflow queries. Must differ from every other token. |
| `DW_RUNTIME_CREDENTIALS_ENABLED` | `false` | Enable durable, namespace-bound operator and worker credentials managed through the admin API. |
| `DW_HTTP_ACCESS_LOG` | `false` | Set to `true` or `1` to write request timing JSON to stderr. |
| `DW_HTTP_BODY_READ_TIMEOUT_SECONDS` | `60` | Seconds a request body may take to arrive in full. A slower body is refused with `408 request_body_timeout` and the connection is closed. External payload uploads keep their own transfer deadline. |
| `DW_HTTP_HEADER_READ_TIMEOUT_SECONDS` | `30` | Seconds HTTP/1 request headers may take to arrive in full. A slower connection is closed before reaching middleware or authentication. |
| `DW_INVOCABLE_CARRIERS_PATH` | (unset) | Path to a `durable-workflow.invocable-carriers.config` JSON file: the only endpoints `invocable_http` service-call bindings may reach. Read once at startup; an invalid file refuses startup, naming the carrier and the rule. Unset, no carrier is configured: a workflow's call to an `invocable_http` operation fails with `invocable_carrier_unavailable`, and a client call stays `accepted`. See [invocable carriers](#invocable-carriers). |
| `DW_AUTH_FAILURE_LIMIT` | `30` | Maximum failed authentication attempts per client IP within `DW_AUTH_FAILURE_WINDOW_SECONDS` before further unauthenticated or unknown-token requests are refused with `429 auth_rate_limited` and `Retry-After`. Valid static role tokens still pass. Set `0` to disable throttling. |
| `DW_AUTH_FAILURE_WINDOW_SECONDS` | `60` | Fixed window length (1 to 3600 seconds) for `DW_AUTH_FAILURE_LIMIT`. |
| `DW_AUTH_NEGATIVE_CACHE_TTL_SECONDS` | `5` | Seconds (0 to 300) to negatively cache unknown runtime-credential token hashes in memory so repeated bad tokens do not query the database. Invalidated immediately on credential upsert or rotation; transient database errors are never cached. |
| `DW_TRUSTED_PROXIES` | (unset) | Comma-separated IP addresses or IPv4/IPv6 CIDRs of trusted reverse proxies. Only requests whose direct peer IP matches this list read client IPs from `X-Forwarded-For` (rightmost untrusted hop). |
| `DW_AUTH_FAILURE_LOG_CLIENT_IP` | `true` | Include `client_ip` in structured `auth_failure` stderr log lines when available. Set `false` to omit client IP addresses from auth-failure logs. |
| `DW_TRANSITION_RUN_SNAPSHOT` | `true` | Within one write transaction, serve repeated reads of the same run row, worker registration and SDK behavior flag activation from the first read, until the transaction writes them. Responses and history are unchanged. Set `0` or `false` to read every time. |
| `DW_MYSQL_GROUP_COMMIT` | `false` | MySQL and MariaDB only. Set `1` or `true` to let a transition that reaches the head of the writer queue take up to three joinable transitions already queued behind it into one database transaction: workflow-task completions (with their local-activity markers), activity completions and v2 activity continuations. Each runs in its own savepoint and they share one `COMMIT`. Answers, history and fencing are unchanged, and an idle server commits each transition alone. It helps when commits are slow (network storage, `sync_binlog=1` on slow disks) and the writer queue is rarely empty. PostgreSQL and SQLite ignore it. Operator metrics report `group_commit` while it is on. It stays off by default: on the two-core reference benchmark it cut wall time by 2% (five-steps) and 9% (five-local-steps) and target CPU by about 3%, short of the 10% bar for a default. After turning it on, keep it if `group_commit.commits_by_members_1_to_4` shows a real share of commits carrying two or more turns; otherwise turn it off. See [MySQL group commit](design/mysql-group-commit.md#decision-off-by-default). |
| `DW_ASYNC_RUN_SUMMARY` | `false` | MySQL, MariaDB and PostgreSQL. Set `1` or `true` to project a run's summary (`workflow_run_summaries`: liveness, wait, next task, history counts) after the transition commits instead of under the writer lock. The transition writes one `dw_run_summary_outbox` row in place of the projection, and a background projector on the maintenance connection recomputes the same row outside the lock. A projection is applied only while its outbox row is still the run's newest, so an older projection never overwrites a newer one. Run descriptions, observations, history exports, diagnostics, Waterline operator views, Prometheus metrics, the retention pass and operator repairs wait, at most 1 s, for the projections committed before they began, on any node. Direct database readers can see a summary up to about 100 ms old, while the projector gathers queued runs into one transaction; visibility lists read the runs themselves and are unaffected. The maintenance loop sweeps outbox rows left by a crash on its first tick after start and every 15 s while the setting is on. SQLite ignores it. Off by default. See [run summaries after commit](design/async-run-summary.md). |
| `DW_WATERLINE_ENABLED` | `false` | Serve the [operator UI (Waterline)](#operator-ui-waterline), its sessions and its cookie-authenticated API under `DW_WATERLINE_PATH`. A Server built without the UI refuses to start with this on. |
| `DW_WATERLINE_PATH` | `/waterline` | Absolute base path for Waterline, with no trailing slash, not under `/api` or `/metrics`. |
| `DW_WATERLINE_COOKIE_SECURE` | by address | Whether the session cookie is `Secure`. Unset: yes, except for a page on `http://localhost`. |
| `DW_WATERLINE_SESSION_TTL_SECONDS` | `28800` | Absolute session lifetime, from 300 to 86400 seconds. |
| `DW_WATERLINE_SESSION_IDLE_SECONDS` | `1800` | Idle timeout, from 60 seconds up to the lifetime; defaults to the lifetime when that is shorter. |
| `DW_WATERLINE_ENV_NAME` | (unset) | Environment badge name shown by Waterline, at most 64 characters. Replaces `WATERLINE_ENV_NAME`, which is still read when this is unset. |
| `DW_WATERLINE_ENV_COLOR` | `neutral` | Badge color: `blue`, `green`, `orange`, `purple`, `red`, `yellow` or `neutral`. Needs `DW_WATERLINE_ENV_NAME`. Replaces `WATERLINE_ENV_COLOR`. |
| `DW_WORKER_POLL_TIMEOUT` | `30` | Seconds the server holds a poll open. |
| `DW_WORKER_LONG_POLL_MAX_CONCURRENT` | (unset) | Node-wide cap on held workflow and activity long-poll waits. A poll that would wait past it is answered at once with `429 long_poll_capacity_exhausted` and `Retry-After: 1`. Unset or not a number, waits are unbounded; `0` refuses every wait. See [Native long-poll capacity](#native-long-poll-capacity). |
| `DW_WORKER_LONG_POLL_RESERVED_HTTP_WORKERS` | (unset) | Request-pool database connections that worker poll probes leave free for health, readiness and control-plane requests. Unset, none are reserved; the held-poll work listed under [native long-poll capacity](#native-long-poll-capacity) still leaves the request pool's last connection free. |
| `DW_QUERY_TASK_POLL_MAX_CONCURRENT` | (unset) | Node-wide cap on held query-task and update-validation poll waits, separate from `DW_WORKER_LONG_POLL_MAX_CONCURRENT` so idle workflow and activity polls cannot starve live queries. A pending query is still claimed before a poll waits. Unset, waits are unbounded. |
| `DW_EXPIRED_WORKFLOW_TASK_RECOVERY_SCAN_LIMIT` | `5` | Most workflow tasks leased to each stale worker that one poll probe recovers, at least 1. |
| `DW_HISTORY_PAGE_SIZE_DEFAULT` | `500` | Default page size for worker history reads. |
| `DW_HISTORY_PAGE_SIZE_MAX` | `1000` | Maximum page size honored for worker history reads. Every page holds 1 to 1000 events. |
| `DW_QUERY_TASK_TIMEOUT` | `min(max(DW_WORKER_POLL_TIMEOUT + 15, 40), 55)` | Seconds the control plane waits for a worker query response. The default covers one worker long-poll cycle plus dispatch grace, while the 55-second ceiling preserves time to return a structured failure before the standard client transport deadline. |
| `DW_QUERY_TASK_LEASE_TIMEOUT` | `DW_WORKFLOW_TASK_TIMEOUT` | Configured lease timeout for ephemeral query tasks, with a minimum of 1 second. Each claim expires at the earlier of claim time plus this timeout and the original query deadline. A short lease can expire before the caller deadline. |
| `DW_QUERY_TASK_TTL_SECONDS` | `180` | Retention floor for query-task result rows. Effective retention is `max(60, DW_QUERY_TASK_TTL_SECONDS, DW_QUERY_TASK_TIMEOUT + max(1, DW_QUERY_TASK_LEASE_TIMEOUT) + 60)` seconds. Retention does not extend query execution authority. |
| `DW_WORKFLOW_TASK_TIMEOUT` | `60` | Default workflow-task lease timeout (seconds). |
| `DW_ACTIVITY_DEFAULT_MAX_ATTEMPTS` | (unset) | How many attempts an activity gets when its retry policy names no `max_attempts`. Unset, there is no limit. `1` is the default of Server 3.76 and earlier. Applies to activities scheduled from then on. See [Activity attempts](#activity-attempts). |
| `DW_ACTIVITY_TASK_TIMEOUT` | `300` | Default activity-task lease timeout, an integer from 1 to 86400 seconds; any other value refuses startup. |
| `DW_WORKER_STALE_AFTER_SECONDS` | `max(DW_WORKER_HEARTBEAT_INTERVAL_SECONDS * 3, 30)` | Seconds before a worker heartbeat is considered stale. |
| `DW_WORKER_REGISTRATION_RETENTION_SECONDS` | `86400` | Seconds without a heartbeat after which a worker registration is deleted. Never less than `DW_WORKER_STALE_AFTER_SECONDS`. |
| `DW_WORKER_LEASE_CREDENTIAL` | `required` | Which workers must send their current `registration_token` with lease requests. `required`: every worker. `declared`: explicit temporary compatibility opt-down for workers whose registration declares the `lease_registration_token` capability. Unset or blank means `required`; any other value stops startup with `invalid_worker_lease_credential_configuration`. |
| `DW_WORKER_HEARTBEAT_INTERVAL_SECONDS` | `10` | Cadence in seconds advertised to SDK workers for fleet heartbeats, kept between 1 and 3600. |
| `DW_HISTORY_RETENTION_DAYS` | `30` | Default retention for closed-run history, an integer from 1 to 365 days; namespaces can override it. Any other value refuses startup. |
| `DW_MAX_PAYLOAD_BYTES` | `2097152` | Max serialized bytes for a single payload, advertised as `limits.max_payload_bytes` in cluster discovery. |
| `DW_EXTERNAL_PAYLOAD_MAX_BYTES` | `67108864` | Max encoded bytes accepted by the authenticated runtime external-payload transport. |
| `DW_EXTERNAL_PAYLOAD_REQUEST_TIMEOUT` | `30` | Advertised upload/fetch request-timeout budget in seconds. |
| `DW_EXTERNAL_PAYLOAD_UPLOAD_EXPIRY` | `3600` | Seconds an unclaimed uploaded reference remains valid. |
| `DW_MAX_MEMO_BYTES` | `262144` | Max serialized bytes for a schedule's memo, advertised as `limits.max_memo_bytes` in cluster discovery. A workflow run's memo is bounded by `DW_V2_LIMIT_MEMO_SIZE_BYTES`. |
| `DW_MAX_SEARCH_ATTRIBUTES` | `100` | Max search attributes per workflow. |
| `DW_MAX_PENDING_ACTIVITIES` | `2000` | Advertised as `limits.max_pending_activities` in cluster discovery. The per-run cap native enforces is `DW_V2_LIMIT_PENDING_ACTIVITIES`. |
| `DW_MAX_PENDING_CHILDREN` | `2000` | Advertised as `limits.max_pending_children` in cluster discovery. The per-run cap native enforces is `DW_V2_LIMIT_PENDING_CHILDREN`. |
| `DW_COMPRESSION_ENABLED` | `true` | gzip- or deflate-encode JSON responses of 1024 bytes or more when the request's `Accept-Encoding` allows it. |
| `DW_ENV_AUDIT_STRICT` | `0` | `1` makes startup refuse when the audit finds unknown or legacy `DW_*` names. |

These workflow-engine settings use the `DW_V2_*` prefix. Native also reads
each one's `WORKFLOW_V2_*` legacy name when the `DW_V2_*` name is unset.

| `DW_*` name | Default | Description |
| --- | --- | --- |
| `DW_V2_CONTINUE_AS_NEW_EVENT_THRESHOLD` | `10000` | History event count at which continue-as-new is recommended. |
| `DW_V2_CONTINUE_AS_NEW_SIZE_BYTES_THRESHOLD` | `5242880` | Serialized-history byte count at which continue-as-new is recommended. |
| `DW_V2_HISTORY_EVENT_WARNING_THRESHOLD` | `8000` | Event count at which history pressure becomes `approaching`. |
| `DW_V2_HISTORY_SIZE_BYTES_WARNING_THRESHOLD` | `4194304` | Serialized-history byte count at which history pressure becomes `approaching`. |
| `DW_V2_CONTINUE_AS_NEW_FAN_OUT_THRESHOLD` | `200` | Largest recorded parallel group size at which continue-as-new is recommended. |
| `DW_V2_HISTORY_FAN_OUT_WARNING_THRESHOLD` | `160` | Largest recorded parallel group size at which history pressure becomes `approaching`. |
| `DW_V2_HISTORY_EXPORT_SIGNING_KEY` | (unset) | Optional HMAC key authenticating history export archives. |
| `DW_V2_HISTORY_EXPORT_SIGNING_KEY_ID` | (unset) | Optional key identifier recorded alongside signed exports. |
| `DW_V2_UPDATE_WAIT_COMPLETION_TIMEOUT_SECONDS` | `10` | Seconds the server waits for an update to reach a terminal stage when the request omits `wait_timeout_seconds`. Values above 60 are treated as 60; a request may ask for 1 to 60 seconds. |
| `DW_V2_LIMIT_PENDING_ACTIVITIES` | `2000` | Pending or running activities a run may hold. |
| `DW_V2_LIMIT_PENDING_CHILDREN` | `1000` | Open child workflows a run may hold. |
| `DW_V2_LIMIT_PENDING_TIMERS` | `2000` | Pending timers a run may hold. |
| `DW_V2_LIMIT_PENDING_SIGNALS` | `5000` | Received signals a run may hold. |
| `DW_V2_LIMIT_PENDING_UPDATES` | `500` | Accepted updates a run may hold. |
| `DW_V2_LIMIT_PAYLOAD_SIZE_BYTES` | `2097152` | Bytes of one serialized payload. |
| `DW_V2_LIMIT_MEMO_SIZE_BYTES` | `262144` | Bytes of a workflow run's memo. |
| `DW_V2_LIMIT_HISTORY_TRANSACTION_SIZE` | `5000` | History events one workflow-task completion or Waterline v1 projection import may write. |
| `DW_V2_LIMIT_HISTORY_TRANSACTION_BYTES` | four workflow-task completion caps, `134217728` by default | History bytes one workflow-task completion or Waterline v1 projection import may write. Zero disables this dimension. Unset, native uses four times `limits.max_workflow_task_completion_bytes` (never below 16 MiB), so a completion the wire cap admits, whose scheduled activities repeat their arguments in history, can be recorded. A completion over any history-transaction limit is refused with `409` and names `limit_kind`, `current_value` and `configured_limit`. |
| `DW_V2_TASK_REPAIR_LOOP_THROTTLE_SECONDS` | `5` | Minimum seconds between throttled task-repair passes, shared across scopes in the same process. `0` disables the throttle. |
| `DW_V2_MATCHING_ROLE_QUEUE_WAKE` | `true` | `false` or `0` turns off the maintenance loop's repair pass, which recovers expired and orphaned tasks. Timers, schedules and deadlines still fire. Native has no separate repair process, so leave it unset. |

##### Settings native refuses

Native refuses to start unless each of these settings is unset or keeps the
listed value.

| Reason | Settings and accepted values |
| --- | --- |
| Native runs only as a standalone HTTP server process. | `DW_MODE`: unset or `service`<br />`DW_SERVER_PROCESS_CLASS`: unset or not `scheduler_node` or `worker_node`<br />`DW_SERVER_TOPOLOGY_SHAPE`: unset or not `embedded` or `split_control_execution` |
| Native hands tasks only to polling workers. | `DW_TASK_DISPATCH_MODE`: unset or `poll` |
| Native serves `default` to requests that name no namespace. | `DW_DEFAULT_NAMESPACE`: unset or `default` |
| Native has only its built-in token authentication. It has no auth-provider hook, no named principal tokens and no role-only mode. | `DW_AUTH_PROVIDER`: unset or empty<br />`DW_PRINCIPAL_TOKENS`: unset or empty<br />`DW_AUTH_BACKWARD_COMPATIBLE`: unset or `true` |
| Native never trusts forwarded attribution headers. | `DW_TRUST_FORWARDED_ATTRIBUTION_HEADERS`: unset or `false` |
| Native implements one worker protocol version. | `DW_WORKER_PROTOCOL_VERSION`: unset or the version in cluster discovery's `worker_protocol.version` |
| Native has no external executor configuration. | `DW_EXTERNAL_EXECUTOR_CONFIG_PATH`: unset or empty<br />`DW_EXTERNAL_EXECUTOR_CONFIG_OVERLAY`: unset or empty |
| Native has no task admission limits. | `DW_WORKFLOW_TASK_MAX_ACTIVE_LEASES_PER_QUEUE`, `DW_WORKFLOW_TASK_MAX_ACTIVE_LEASES_PER_NAMESPACE`, `DW_WORKFLOW_TASK_MAX_DISPATCHES_PER_MINUTE`, `DW_WORKFLOW_TASK_MAX_DISPATCHES_PER_MINUTE_PER_NAMESPACE`, `DW_ACTIVITY_TASK_MAX_ACTIVE_LEASES_PER_QUEUE`, `DW_ACTIVITY_TASK_MAX_ACTIVE_LEASES_PER_NAMESPACE`, `DW_ACTIVITY_TASK_MAX_DISPATCHES_PER_MINUTE`, `DW_ACTIVITY_TASK_MAX_DISPATCHES_PER_MINUTE_PER_NAMESPACE`: unset, empty or not a positive number<br />`DW_TASK_QUEUE_ADMISSION_OVERRIDES`: unset or `{}` |
| Native has no namespace request admission limits. | `DW_NAMESPACE_MAX_CONCURRENT_REQUESTS`, `DW_NAMESPACE_HARD_MAX_CONCURRENT_REQUESTS`, `DW_NAMESPACE_MAX_REQUESTS_PER_MINUTE`, `DW_NAMESPACE_HARD_MAX_REQUESTS_PER_MINUTE`: unset or empty<br />`DW_NAMESPACE_ADMISSION_OVERRIDES`: unset or `{}` |
| Native has no namespace durable-state limits. | `DW_NAMESPACE_DURABLE_LIMITS`, `DW_NAMESPACE_DURABLE_HARD_LIMITS`, `DW_NAMESPACE_DURABLE_OVERRIDES`: unset or `{}` |
| Native has no service boundary policy. | `DW_SERVICE_BOUNDARY_CROSS_NAMESPACE_DEFAULT`: unset or `allow`<br />`DW_SERVICE_BOUNDARY_NAMESPACE_OVERRIDES`: unset or `{}`<br />`DW_SERVICE_BOUNDARY_MAX_IN_FLIGHT`, `DW_SERVICE_BOUNDARY_HARD_MAX_IN_FLIGHT`, `DW_SERVICE_BOUNDARY_NAMESPACE_MAX_IN_FLIGHT`, `DW_SERVICE_BOUNDARY_RATE_LIMIT_PER_MINUTE`, `DW_SERVICE_BOUNDARY_HARD_RATE_LIMIT_PER_MINUTE`, `DW_SERVICE_BOUNDARY_NAMESPACE_RATE_LIMIT_PER_MINUTE`: unset or empty |
| Native cannot apply a changed pending query task cap. | `DW_QUERY_TASK_MAX_PENDING_PER_QUEUE`: unset or `1024` |
| Native cannot apply a changed metrics series limit. | `DW_METRICS_PROMETHEUS_ACTIVITY_SERIES_LIMIT`, `DW_METRICS_PROMETHEUS_TASK_QUEUE_SERIES_LIMIT`, `DW_METRICS_PROMETHEUS_WORKFLOW_SERIES_LIMIT`: unset or `100`<br />`DW_METRICS_WORKFLOW_TASK_FAILURE_TYPE_LIMIT`: unset or `20` |
| Native cannot apply a changed Nexus operation limit. | `DW_MAX_NEXUS_OPERATIONS_PER_CALLER`: unset or `200`<br />`DW_MAX_OPERATION_NAME_LENGTH`: unset or `256` |
| Native stores external payloads only on its local disk. | `DW_EXTERNAL_PAYLOAD_S3_BUCKET`: unset or empty |
| Native does not publish package provenance. | `DW_EXPOSE_PACKAGE_PROVENANCE`: unset or `false` |
| Native does not run Workflow 1 workflows. | `DW_V1_ENABLED`: unset or `false` |
| Native has no memo migration recovery mode. | `DW_WORKFLOW_MEMO_MIGRATION_RECOVERY`: unset or empty |
| Native keeps workflow tables on its one database connection. | `DW_STORAGE_CONNECTION`: unset, empty or the `DB_CONNECTION` name |
| Native does not convert pre-UTC schedule timestamps. | `DW_V2_LEGACY_SCHEDULE_STORAGE_TIMEZONE`: unset or empty |
| Native pins runs to registered worker build ids only; it has no server-wide compatibility markers. | `DW_V2_NAMESPACE`, `DW_V2_CURRENT_COMPATIBILITY`, `DW_V2_SUPPORTED_COMPATIBILITIES`, `DW_V2_COMPATIBILITY_NAMESPACE`: unset or empty<br />`DW_V2_COMPATIBILITY_HEARTBEAT_TTL`: unset or `30` |
| Native always pins runs to their recorded workflow definition. | `DW_V2_PIN_TO_RECORDED_FINGERPRINT`: unset or `true` |
| Native cannot apply a changed structural limit. | `DW_V2_LIMIT_COMMAND_BATCH_SIZE`: unset or `1000` |
| Native cannot apply changed task repair timing. | `DW_V2_TASK_REPAIR_REDISPATCH_AFTER_SECONDS`: unset or `3`<br />`DW_V2_TASK_REPAIR_SCAN_LIMIT`: unset or `25`<br />`DW_V2_TASK_REPAIR_FAILURE_BACKOFF_MAX_SECONDS`: unset or `60` |
| Native does not report a multi-node declaration. | `DW_V2_MULTI_NODE`: unset or `false` |
| Native does not validate worker fleet compatibility. | `DW_V2_FLEET_VALIDATION_MODE`: unset or not `fail` |
| Native reports no payload codec issues. New payloads are always Avro. | `DW_SERIALIZER`: unset, empty or `avro` |

The admission, durable-state and service-boundary maps must also be JSON
objects: malformed JSON, arrays, scalars and explicit `null` refuse startup,
as described above.

##### Settings native ignores

Native accepts these settings with any value and they change nothing:

| Settings | Why native ignores them |
| --- | --- |
| `DW_SIGNATURE_KEY`, `DW_WORKER_SIGNATURE_KEY`, `DW_OPERATOR_SIGNATURE_KEY`, `DW_ADMIN_SIGNATURE_KEY` | Native has no signature authentication; it refuses `DW_AUTH_DRIVER=signature`. |
| `DW_CALLER_TYPE_HEADER`, `DW_CALLER_LABEL_HEADER`, `DW_AUTH_STATUS_HEADER`, `DW_AUTH_METHOD_HEADER` | Native never reads forwarded attribution headers. |
| `DW_WORKER_POLL_INTERVAL_MS`, `DW_WORKER_POLL_SIGNAL_CHECK_INTERVAL_MS`, `DW_WAKE_SIGNAL_TTL_SECONDS`, `DW_POLLING_CACHE_PATH` | Native wakes held polls in process and keeps no polling cache. |
| `DW_WORKER_LONG_POLL_MAX_CONCURRENT_PER_NAMESPACE`, `DW_QUERY_TASK_POLL_MAX_CONCURRENT_PER_NAMESPACE` | Native's long-poll caps are node-wide only. |
| `DW_MAX_TASKS_PER_POLL` | A native poll leases at most one task. |
| `DW_SQLITE_CLAIM_LOCK_TTL_SECONDS`, `DW_SQLITE_CLAIM_LOCK_WAIT_SECONDS` | Native's SQLite backend has no cache-backed claim gate. |
| `DW_DUE_TIMER_RECOVERY_SCAN_LIMIT`, `DW_EXPIRED_WORKFLOW_TASK_RECOVERY_TTL_SECONDS` | Native has no per-poll timer recovery scan and no recovery pass interval. |
| `DW_MAX_HISTORY_EVENTS` | No Server release reads it and history per run is not capped. Bound long histories with continue-as-new. |
| `DW_EXTERNAL_PAYLOAD_S3_ACCESS_KEY_ID`, `DW_EXTERNAL_PAYLOAD_S3_SECRET_ACCESS_KEY`, `DW_EXTERNAL_PAYLOAD_S3_SESSION_TOKEN`, `DW_EXTERNAL_PAYLOAD_S3_REGION`, `DW_EXTERNAL_PAYLOAD_S3_ENDPOINT`, `DW_EXTERNAL_PAYLOAD_S3_USE_PATH_STYLE_ENDPOINT` | Native stores external payloads only on its local disk; it refuses a non-empty `DW_EXTERNAL_PAYLOAD_S3_BUCKET`. |
| `DW_OBSERVABILITY_BAGGAGE_ALLOWLIST` | Native trace origins carry only `traceparent` and discard baggage. |
| `DW_PACKAGE_PROVENANCE_PATH` | Native does not publish package provenance. |
| `DW_BOOTSTRAP_RETRIES`, `DW_BOOTSTRAP_DELAY_SECONDS` | Native has no bootstrap entrypoint. It waits at startup until its database is reachable or the process is stopped. |
| `DW_V2_TASK_DISPATCH_MODE` | Native hands tasks only to polling workers. |
| `DW_V2_UPDATE_WAIT_POLL_INTERVAL_MS` | Native has no update-stage poll interval setting. |
| `DW_V2_GUARDRAILS_BOOT`, `DW_V2_LIMIT_WARNING_THRESHOLD_PERCENT` | Native has no boot-time guardrail report and no structural limit warnings. |
| `DW_V2_LIMIT_SEARCH_ATTRIBUTE_SIZE_BYTES` | Native bounds search attributes with `DW_MAX_SEARCH_ATTRIBUTES`, `DW_MAX_SEARCH_ATTRIBUTE_KEY_LENGTH` and `DW_MAX_SEARCH_ATTRIBUTE_VALUE_BYTES`. |
| `DW_V2_VALIDATE_CACHE_BACKEND`, `DW_V2_CACHE_VALIDATION_MODE` | Native has no long-poll cache backend to validate. |
| `DW_V2_TENANCY_ORGANIZATION`, `DW_V2_TENANCY_PROJECT`, `DW_V2_TENANCY_ENVIRONMENT` | Native reports no tenancy labels. |

Legacy `WORKFLOW_*`, `WORKFLOW_V2_*` and `ACTIVITY_*` names are still honored
as fallbacks. The startup audit logs a rename hint for each one it sees, and
`DW_ENV_AUDIT_STRICT=1` refuses to start with any of them.

## Writing Workers

Workers in any language connect to the server via HTTP. The protocol is simple:

1. **Register** the worker with supported types
2. **Poll** for tasks (long-poll, server holds connection)
3. **Execute** the task locally
4. **Complete** or **fail** the task back to the server
5. **Heartbeat** for long-running activities

### PHP (using the SDK)
```php
use DurableWorkflow\Client;
use DurableWorkflow\Worker;

$client = new Client('http://localhost:8080', token: 'WORKER_TOKEN');

$worker = new Worker($client, taskQueue: 'default');
$worker->registerWorkflow(MyWorkflow::class);
$worker->registerActivity(MyActivity::class);
$worker->run();
```

### Python
```python
from durable_workflow import Client, Worker, workflow, activity

client = Client("http://localhost:8080", token="WORKER_TOKEN", namespace="default")

worker = Worker(
    client,
    task_queue="default",
    workflows=[MyWorkflow],
    activities=[my_activity],
)
await worker.run()
```

### Rust

The Rust SDK is developed and released independently in the
[durable-workflow/sdk-rust](https://github.com/durable-workflow/sdk-rust)
repository. Installation and API guidance are available from the
[Rust SDK documentation](https://rust.durable-workflow.com/).

### TypeScript

The TypeScript SDK is developed and released independently in the
[durable-workflow/sdk-typescript](https://github.com/durable-workflow/sdk-typescript)
repository and published to npm as
[`@durable-workflow/sdk`](https://www.npmjs.com/package/@durable-workflow/sdk).
Installation and API guidance are available from the
[TypeScript SDK documentation](https://typescript.durable-workflow.com/).

MIT
