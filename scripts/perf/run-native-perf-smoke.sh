#!/usr/bin/env bash
# Runs scripts/perf/native_perf_smoke.py against the published Native stack
# (docker-compose.published.yml: Native and MySQL), then removes the stack.
# Env: DW_SERVER_IMAGE (default: the Compose file's), DW_PERF_COMPOSE_PROJECT,
# DW_PERF_OUTPUT_DIR (inside the checkout);
# extra arguments go to native_perf_smoke.py.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
project="${DW_PERF_COMPOSE_PROJECT:-native-perf-${GITHUB_RUN_ID:-local}-${GITHUB_RUN_ATTEMPT:-1}-${GITHUB_JOB:-smoke}}"
output="${DW_PERF_OUTPUT_DIR:-$root/build/perf}"
token="native-perf-smoke-$(openssl rand -hex 12)"
export DW_SERVER_IMAGE="${DW_SERVER_IMAGE:-}" DW_AUTH_TOKEN="$token" SERVER_BIND_ADDRESS=127.0.0.1 SERVER_PORT=0

compose() {
  docker compose -p "$project" -f "$root/docker-compose.published.yml" "$@"
}
cleanup() {
  local status=$?
  if [[ "$status" != 0 ]]; then
    mkdir -p "$output"
    compose logs --no-color --tail 200 >"$output/compose.log" 2>&1 || true
  fi
  compose down -v --remove-orphans >/dev/null 2>&1 || true
  exit "$status"
}
trap cleanup EXIT

compose up -d --wait --wait-timeout 300 server
endpoint="$(compose port server 8080)"
[[ "$endpoint" =~ ^127\.0\.0\.1:[1-9][0-9]{0,4}$ ]] || { echo "Unexpected server endpoint: $endpoint" >&2; exit 1; }
container="$(compose ps -q server)"
[[ "$container" =~ ^[0-9a-f]{12,64}$ ]] || { echo "Could not resolve the server container." >&2; exit 1; }

# Plain HTTP to the server's loopback-only port.
smoke_args=(--token "$token" --container "$container" --output "$output")
cd "$root"
python3 scripts/perf/native_perf_smoke.py --base-url "http://$endpoint" "${smoke_args[@]}" "$@" # NOSONAR
