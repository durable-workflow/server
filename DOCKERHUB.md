# Durable Workflow Server

Write a process with many steps as ordinary code. The Server records each finished step, so after a crash, a deploy or a three-day wait the work carries on where it stopped.

It is one process and a database. Your code runs in your own workers, written in Go, PHP, Python, Rust or TypeScript, and they talk to the Server over plain HTTP.

- **Documentation:** https://durable-workflow.com/docs/introduction/
- **Source and releases:** https://github.com/durable-workflow/server
- **Example applications:** https://github.com/durable-workflow/sample-app

## Start it

```bash
docker rm -f durable-workflow-server >/dev/null 2>&1 || true
docker run -d --pull always --name durable-workflow-server \
  -p 127.0.0.1:8080:8080 \
  -v durable-workflow-quickstart:/app/database \
  -e DW_AUTH_TOKEN=dev-token \
  -e DW_WATERLINE_ENABLED=true -e DW_WATERLINE_COOKIE_SECURE=false \
  durableworkflow/server:3 &&
until curl -sf http://localhost:8080/api/ready >/dev/null; do sleep 1; done &&
echo "The Server is ready."
```

Then [run your first workflow](https://durable-workflow.com/docs/quickstart/#choose-one-language) in Go, PHP, Python, Rust or TypeScript, and watch it at http://localhost:8080/waterline/. Sign in with `dev-token`.

This keeps its data in SQLite, in the volume `durable-workflow-quickstart`. To remove both: `docker rm -f durable-workflow-server && docker volume rm durable-workflow-quickstart`.

## Run it for real

- **MySQL, MariaDB or PostgreSQL** with Compose: [self-hosting reference](https://github.com/durable-workflow/server/blob/main/docs/server-reference.md)
- **Kubernetes:** `oci://ghcr.io/durable-workflow/charts/durable-workflow`

Before others use your Server, set a strong `DW_AUTH_TOKEN`, put HTTPS in front of it and pin the image to a version.

## Tags

- `3`, `3.<minor>` and `latest` move with each release. In production, use `3.<minor>.<patch>` or a digest.
- `2.x` is the retired PHP Server. It gets no security fixes; see the [retirement notice](https://github.com/durable-workflow/server/blob/main/docs/security/retired-php-server-2026-11-13.md) and [how to move to the current Server](https://github.com/durable-workflow/server/blob/main/docs/upgrading.md#from-the-php-server).

Durable Workflow is open source and paid for by its sponsors: https://github.com/sponsors/durable-workflow
