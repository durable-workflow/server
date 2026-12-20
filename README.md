# Durable Workflow Server

[![Quality Gate](https://sonarcloud.io/api/project_badges/measure?project=durable-workflow_server&metric=alert_status)](https://sonarcloud.io/summary/new_code?id=durable-workflow_server)
[![Tests](https://github.com/durable-workflow/server/actions/workflows/native-source.yml/badge.svg?branch=main)](https://github.com/durable-workflow/server/actions/workflows/native-source.yml)
[![Release](https://img.shields.io/github/v/release/durable-workflow/server)](https://github.com/durable-workflow/server/releases/latest)
[![Docker Pulls](https://img.shields.io/docker/pulls/durableworkflow/server)](https://hub.docker.com/r/durableworkflow/server)
[![License](https://img.shields.io/github/license/durable-workflow/server)](LICENSE)

Durable Workflow gives you workflow semantics without a cluster, a
gRPC/Protobuf toolchain, or FFI-wrapped SDKs. You can
[self-host the Server in minutes](#run-server) and write a
[protocol-compliant worker](resources/platform-protocol-specs/worker-protocol-api.openapi.yaml)
in any language over plain HTTP.

Durable Workflow Server is the self-hosted, language-neutral runtime for
durable workflows. It records workflow state and history, matches tasks to
workers, fires timers and schedules, manages namespaces, and resumes execution
after process or infrastructure restarts.

Applications connect through first-party Go, PHP, Python, Rust, and
TypeScript SDKs. Workers run in your application environment and can scale
independently from Server.

[Documentation](https://durable-workflow.com/docs/introduction/) | [Sample App](https://github.com/durable-workflow/sample-app) | [CLI](https://github.com/durable-workflow/cli) | [Operator UI](#operator-ui)

## Run Server

The published Compose stack starts the native Server with MySQL. One-shot
services prepare the schema before Server starts. The administrator service
applies only the staged checkpoint DDL when MySQL requires it. Server runs its
API and maintenance loop with the scoped database account.

In a repository checkout, `docker compose up -d --wait` uses the same Native
stack under a separate development project. Set `DW_AUTH_TOKEN` before starting.

```bash
curl -fsSLO https://raw.githubusercontent.com/durable-workflow/server/main/docker-compose.published.yml

export DW_AUTH_TOKEN=dev-token
docker compose -f docker-compose.published.yml up -d --wait

curl http://localhost:8080/api/health
curl http://localhost:8080/api/ready
curl -H "Authorization: Bearer $DW_AUTH_TOKEN" \
  http://localhost:8080/api/cluster/info
```

The file requires `DW_AUTH_TOKEN` and publishes the API on `127.0.0.1` only;
set `SERVER_BIND_ADDRESS` to a protected private interface for remote access and
terminate HTTPS at a reverse proxy. This development configuration uses the
shared `dev-token`. Production
deployments must set a strong `DW_AUTH_TOKEN` (native accepts it for every
role), should add role-scoped worker, operator, and administrator tokens, and
should pin the Server image by version or digest. See the
[self-hosting reference](docs/server-reference.md) for SQLite, production
Compose, authentication, backup, upgrade, API, and configuration guidance.
For a tested recovery sequence, see the
[self-hosted backup and restore procedure](docs/self-hosted-backup-and-restore.md).
Readiness checks database connectivity and setup. A successful check does not
verify database write capacity. See [database storage recovery](docs/database-storage-recovery.md)
for full disks, tablespaces and temporary storage.

Install the current CLI for server administration and workflow inspection:

```bash
curl -fsSL https://durable-workflow.com/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
```

## Operator UI

Server 3.52.1 and later include Waterline, the operator UI. It is off by
default. Turn it on with one setting:

```bash
export DW_WATERLINE_ENABLED=true
```

Then open `https://<server>/waterline/` and sign in with a viewer, operator or
admin token (`DW_VIEWER_TOKEN`, `DW_OPERATOR_TOKEN` or `DW_ADMIN_TOKEN`).
`DW_WATERLINE_PATH` moves it to another path. The UI is English only, loads
nothing from other hosts and sends no telemetry. Serve it on an origin of its
own, behind HTTPS. See
[Operator UI (Waterline)](docs/server-reference.md#operator-ui-waterline) for
sessions, reverse proxies and every setting.

Waterline is part of the Server, so it needs no separate service. The old
standalone `durableworkflow/waterline` image gets security fixes until
2027-06-30. To move from it, follow
[Moving to the Server's built-in Waterline](https://durable-workflow.com/docs/waterline-migration/).

## Deploy

[![Deploy to Render](https://render.com/images/deploy-to-render-button.svg)](https://render.com/deploy?repo=https://github.com/durable-workflow/server)
[![Deploy to DigitalOcean](https://www.deploytodo.com/do-btn-blue.svg)](https://cloud.digitalocean.com/apps/new?repo=https://github.com/durable-workflow/server/tree/main)

Both templates run one native Server instance from the published image pinned
in [`Dockerfile.deploy`](Dockerfile.deploy). The provider terminates HTTPS and
routes to port `8080`. Server initializes a new PostgreSQL database on first
start and keeps workflow state there across container replacements. Check
`/api/health` for liveness and `/api/ready` for database readiness. Use the
provider's HTTPS URL in your SDK clients and workers.

- **Render** provisions a paid web service and managed PostgreSQL instance.
  Read the generated `DW_AUTH_TOKEN` in the web service's **Environment** tab.
- **DigitalOcean App Platform** provisions a paid web service and a PostgreSQL
  dev database for evaluation. Set `DW_AUTH_TOKEN` under **Environment
  Variables** before deploying, using a random value such as the output of
  `openssl rand -hex 32`. Dev databases have [no built-in backup feature](https://docs.digitalocean.com/products/app-platform/support/#how-do-i-back-up-my-dev-database-on-app-platform).
  Before using it for production, [convert it to managed PostgreSQL](https://docs.digitalocean.com/products/app-platform/how-to/manage-databases/#upgrade-a-dev-database-to-a-managed-database)
  and confirm your app is a trusted source for the database.

| Variable | Requirement | Purpose |
| --- | --- | --- |
| `DW_AUTH_TOKEN` | Required secret | Shared bearer token with access to all API roles. |
| `DB_CONNECTION` | Set by template | `pgsql` selects PostgreSQL. |
| `DB_URL` | Bound by provider | PostgreSQL connection URL. For a new install, use an empty database and grant the Server user permission to create tables in `public`. |
| `DB_SSLMODE` | Set by template | `require` enforces TLS for database connections. |
| `DW_BIND_ADDRESS` | Image default | `0.0.0.0:8080`. On Render the template also sets the platform's `PORT` to `8080`. |
| `DW_WORKER_TOKEN`, `DW_OPERATOR_TOKEN`, `DW_ADMIN_TOKEN` | Optional secrets | Role-scoped bearer tokens. Use the worker token in SDK workers when configured. |

Keep namespace external payload storage disabled on these templates. They use
ephemeral container filesystems. On a Docker host, mount `/app/database` for
[SQLite](docs/server-reference.md#official-image--sqlite) and `/app/storage`
if you enable [native local external payload storage](docs/contracts/external-payload-storage.md#native-local-storage-policy-changes).
For a single-host MySQL deployment, use the [published Compose stack](#run-server).

Before upgrading, check the [release notes](https://github.com/durable-workflow/server/releases)
and back up PostgreSQL. Run `docker buildx imagetools inspect durableworkflow/server:<release-tag>`
and compare its top-level `Digest` to the `FROM` digest in `Dockerfile.deploy`
at the revision you want to deploy.

- **Render** has a [Deploy a specific commit](https://render.com/docs/deploys#deploying-a-specific-commit)
  action under **Manual Deploy**. Select the verified commit there.
- **DigitalOcean** pulls the latest revision of the connected branch when you
  choose [Actions → Deploy](https://docs.digitalocean.com/products/app-platform/how-to/manage-deployments/#view-your-apps-deployments-using-the-control-panel).
  Check that branch’s current revision before deploying.

To control when the pin changes, fork the repository, change the repository
URL in your provider manifest to your fork, and deploy from that fork.

## Choose an SDK

| Language | Guide and API reference | Package |
| --- | --- | --- |
| Go | [go.durable-workflow.com](https://go.durable-workflow.com/) | [`go.durable-workflow.com/sdk`](https://pkg.go.dev/go.durable-workflow.com/sdk) |
| PHP | [php.durable-workflow.com](https://php.durable-workflow.com/) | [`durable-workflow/sdk`](https://packagist.org/packages/durable-workflow/sdk) |
| Python | [python.durable-workflow.com](https://python.durable-workflow.com/) | [`durable-workflow`](https://pypi.org/project/durable-workflow/) |
| Rust | [rust.durable-workflow.com](https://rust.durable-workflow.com/) | [`durable-workflow`](https://crates.io/crates/durable-workflow) |
| TypeScript | [typescript.durable-workflow.com](https://typescript.durable-workflow.com/) | [`@durable-workflow/sdk`](https://www.npmjs.com/package/@durable-workflow/sdk) |

SDK clients start and inspect workflows. SDK workers register workflow and
activity types, poll named task queues, execute user code, and report results
to Server. Type names and portable Avro values form the cross-language
contract, so a workflow in one language can dispatch activities to another.

## Deployment Paths

| Deployment | Use it for | Guide |
| --- | --- | --- |
| SQLite containers | Local evaluation with minimal infrastructure | [Official image and SQLite](docs/server-reference.md#official-image--sqlite) |
| Compose with MySQL | Development and single-host production | [Compose deployment](docs/server-reference.md#official-image--compose) |
| Small cluster | Multiple API nodes with external persistence | [Small-cluster contract](docs/small-cluster-validation.md) |
| Kubernetes | Native API replicas on Kubernetes | [Helm chart](k8s/helm/durable-workflow/README.md) |
| Active/passive regions | Operator-controlled regional failover | [Multi-region contract](docs/multi-region-validation.md) |

Server supports SQLite for a single-node runtime and MySQL or PostgreSQL for
shared durable state. Every API replica runs its maintenance in process and
coordinates through the shared database, so multi-node deployments need no
Redis, queue worker or scheduler process. The database remains authoritative
for workflow history.
External payloads use the `local` driver, a filesystem directory. In a
multi-node deployment, mount the same
[shared directory](docs/contracts/external-payload-storage.md#self-hosted-backing-storage)
at the same path on every Server process.

## Capabilities

- Durable workflow and activity execution with retries, timeouts, and heartbeats
- Signals, queries, updates, timers, schedules, and child workflows
- Search attributes, memo, history export, and namespace retention policies
- Worker sessions, task-queue routing, build rollout controls, and backpressure
- Role-scoped authentication and machine-readable capability discovery
- External payload storage for large encoded values
- Waterline-compatible operational APIs and Prometheus metrics

## Capacity

Published throughput uses [DW Standard Workflow v1](benchmarks/capacity/README.md),
a versioned one-activity workflow with fixed Avro payloads, history shape,
concurrency, warmup, measurement, and qualification rules. Capacity suite 2.0.0
measures it on the native Server; suite 1.9.0, which measured the retired PHP
2.x Server, is kept as historical evidence only. Timer, signal,
query, replay, fanout, and mixed workloads are reported separately so a
generic "workflows per second" number cannot hide the workload being measured.

## Reference

- [Self-hosting, HTTP API, authentication, and configuration](docs/server-reference.md)
- [Control-plane OpenAPI contract](resources/platform-protocol-specs/control-plane-api.openapi.yaml)
- [Worker protocol OpenAPI contract](resources/platform-protocol-specs/worker-protocol-api.openapi.yaml)
- [Worker command declarations and durable snapshots](docs/worker-command-contracts.md)
- [Worker stream AsyncAPI contract](resources/platform-protocol-specs/worker-protocol-stream.asyncapi.yaml)
- [Capacity definitions and benchmark suite](benchmarks/capacity/README.md)
- [Bounded-growth policy](docs/bounded-growth.md)
- [Storage-pressure admission](docs/storage-admission.md)
- [External payload storage contract](docs/contracts/external-payload-storage.md)
- [Formal verification: what is machine-checked](docs/formal-verification.md)
- [Helm upgrade guide](k8s/helm/durable-workflow/docs/UPGRADING.md)

## Development

Use the [published native Compose stack](#run-server) for local SDK and
integration work. To build Server from a checkout, use `Dockerfile.native`
or the [pinned Rust toolchain](rust-toolchain.toml).

Repository checks and focused test commands are documented in
[CONTRIBUTING.md](CONTRIBUTING.md). Bugs and feature requests belong in
[GitHub Issues](https://github.com/durable-workflow/server/issues). The
[native publication and alias-promotion runbook](docs/native-release-promotion.md)
describes the separate qualification and protected release phases.

Published-image qualification runs from the release tag itself, so the runner
and the producer are the same commit. The qualification subject is the tag, its
commit and the published index, plus the pinned MySQL and QEMU images committed
in `scripts/ci/native-qualification-subject.json`. V2 receipts retain each actual
dependency image, the owned resource scope, body observations and verified
cleanup. The four Compose cells
retain engine target IDs, platform manifests and config digests distinctly, and
run on amd64 hosts; their arm64 server cells use the pinned QEMU helper. These
receipts do not select alias promotion or a GitHub Release.


## License

Durable Workflow Server is released under the [MIT License](LICENSE).
