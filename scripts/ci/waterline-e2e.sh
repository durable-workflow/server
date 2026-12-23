#!/usr/bin/env bash
# Run the Waterline end-to-end tests (server#1691) against a Server image:
# start tests/Integration/WaterlineE2E/compose.yml (the Server with the UI
# under /ops/waterline behind nginx, and Python and Go workers on the
# published SDKs), seed the runs the tests read, then run Playwright through
# the proxy. The Playwright report, traces and every service's log land in
# the results directory; the caller removes the Compose project.
#
# Usage: waterline-e2e.sh SERVER_IMAGE RESULTS_DIRECTORY
# RESOURCE_SCOPE names the Compose project; in Actions it must be unique to
# the workflow job.
set -euo pipefail
[[ $# -eq 2 ]] || { echo "usage: $0 SERVER_IMAGE RESULTS_DIRECTORY" >&2; exit 2; }
root=$(/usr/bin/git rev-parse --show-toplevel)
: "${RESOURCE_SCOPE:?RESOURCE_SCOPE names the Compose project}"
if [[ -n "${GITHUB_RUN_ID:-}" ]]; then
  [[ "$RESOURCE_SCOPE" == "dw-waterline-e2e-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT:?}-${GITHUB_JOB:?}" ]]
fi
export SERVER_IMAGE=$1
results=$(realpath -m "$2")
mkdir -p "$results"
export WATERLINE_E2E_RESULTS=$results
export WATERLINE_E2E_TLS=$(mktemp -d)
export WATERLINE_E2E_USER="$(id -u):$(id -g)"
export WATERLINE_E2E_PROXY_PORT=${WATERLINE_E2E_PROXY_PORT:-0}
compose=(docker compose -p "$RESOURCE_SCOPE" -f "$root/tests/Integration/WaterlineE2E/compose.yml" --profile run)

keep_logs() {
  "${compose[@]}" logs --no-color --timestamps > "$results/compose.log" 2>&1 || true
}
trap 'keep_logs; rm -rf -- "$WATERLINE_E2E_TLS"' EXIT
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=waterline.test -addext subjectAltName=DNS:waterline.test \
  -keyout "$WATERLINE_E2E_TLS/tls.key" -out "$WATERLINE_E2E_TLS/tls.crt" 2>/dev/null

started=$(date +%s)
"${compose[@]}" build --quiet
"${compose[@]}" up --detach --wait server proxy python-worker go-worker
"${compose[@]}" run --rm seed
seeded=$(date +%s)
"${compose[@]}" run --rm playwright
finished=$(date +%s)
echo "Seeded in $((seeded - started)) s; Playwright ran in $((finished - seeded)) s."
