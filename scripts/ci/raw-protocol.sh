#!/usr/bin/env bash
# raw-protocol.sh SERVER CLIENT REPORTS
#
# Runs every ordering of the docs-only protocol client (.github issue 823), in
# the checkout CLIENT, against the debug build SERVER on SQLite. The report and
# the Server's log go to the directory REPORTS. NATIVE_RUST_IMAGE is the image
# the Server runs in. The caller removes the container $RESOURCE_SCOPE-server.
set -euo pipefail
# The workflow's job names its containers after itself. A local run gets its
# own scope.
if [[ -z "${RESOURCE_SCOPE:-}" ]]; then
  RESOURCE_SCOPE="dw-raw-${GITHUB_RUN_ID:-local}-${GITHUB_RUN_ATTEMPT:-1}-${GITHUB_JOB:-raw-protocol}-$$"
fi
server=$(realpath "$1") client=$2 reports=$3
token=$(openssl rand -hex 24)
mkdir -p "$reports"
trap 'docker logs "$RESOURCE_SCOPE-server" > "$reports/server.log" 2>&1 || true' EXIT
docker run -d --name "$RESOURCE_SCOPE-server" --user="$(id -u):$(id -g)" --cpus=2 --memory=2g --memory-swap=2g -p 127.0.0.1:0:8080 \
  --tmpfs /data:mode=1777 -e DW_RUST_EXPERIMENTAL=1 -e DW_RUST_MAINTENANCE_LOOP=1 -e DW_BIND_ADDRESS=0.0.0.0:8080 \
  -e DB_DATABASE=/data/raw.sqlite -e DW_AUTH_TOKEN="$token" \
  -v "$server:/usr/local/bin/server-under-test:ro" --entrypoint=/usr/local/bin/server-under-test "$NATIVE_RUST_IMAGE"
port=$(docker port "$RESOURCE_SCOPE-server" 8080/tcp | sed 's/.*://')
for _ in $(seq 60); do
  if curl -fsS -o /dev/null "http://127.0.0.1:$port/api/ready"; then
    break
  fi
  sleep 1
done
python3 -I "$client/conformance/raw-protocol/run.py" --strict --server "http://127.0.0.1:$port" --token "$token" --report "$reports/report.json"
