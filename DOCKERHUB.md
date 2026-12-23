# Durable Workflow Server

Self-hosted durable workflows without a cluster, a gRPC toolchain or FFI-wrapped SDKs. One container records workflow state and history, matches tasks to workers, fires timers and schedules, and resumes execution after restarts. Workers talk to it over plain HTTP, using the first-party Go, PHP, Python, Rust and TypeScript SDKs or any language.

- **Docs:** https://durable-workflow.com/docs/introduction/
- **Source and releases:** https://github.com/durable-workflow/server
- **Sample App:** https://github.com/durable-workflow/sample-app

## Quick start (SQLite, single node)

```bash
docker volume create durable-workflow-sqlite

docker run --rm --name durable-workflow-server \
  -p 127.0.0.1:8080:8080 \
  -v durable-workflow-sqlite:/app/database \
  -e DW_AUTH_DRIVER=token \
  -e DW_AUTH_TOKEN=dev-token \
  durableworkflow/server:3

curl http://localhost:8080/api/health
curl -H "Authorization: Bearer dev-token" http://localhost:8080/api/cluster/info
```

For MySQL, MariaDB or PostgreSQL, use the published Compose stack:

```bash
curl -fsSLO https://raw.githubusercontent.com/durable-workflow/server/main/docker-compose.published.yml
export DW_AUTH_TOKEN=dev-token
docker compose -f docker-compose.published.yml up -d --wait
```

Kubernetes: the Helm chart is at `oci://ghcr.io/durable-workflow/charts/durable-workflow`.

**Operator UI.** Set `DW_WATERLINE_ENABLED=true` and open `/waterline/`.

## Tags

- `3`, `3.<minor>`, `latest`: the current Native (Rust) Server. Pin `3.<minor>.<patch>` or a digest in production.
- `2.x`: the retired PHP Server. It is unpatched; see the [retirement notice](https://github.com/durable-workflow/server/blob/main/docs/security/retired-php-server-2026-11-13.md) and how to [move to the current Server](https://github.com/durable-workflow/server/blob/main/docs/upgrading.md#from-the-php-server).

`dev-token` is for local use only. Production deployments must set a strong `DW_AUTH_TOKEN` and terminate HTTPS at a proxy. See the [self-hosting reference](https://github.com/durable-workflow/server/blob/main/docs/server-reference.md).

Durable Workflow is open source and sponsor-supported: https://github.com/sponsors/durable-workflow
