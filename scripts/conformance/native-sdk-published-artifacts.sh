#!/usr/bin/env bash
# Published-artifact checks of a native Server through published SDK packages,
# the published `dw` CLI and the Server's built-in Waterline.
#
#   native-sdk-published-artifacts.sh --scope SCOPE --result-dir DIR
#   native-sdk-published-artifacts.sh --cleanup DIR
#
# SCOPE is one of:
#   signals-queries  Signals and queries across PHP and Python SDK workers and
#                    clients and the CLI: ordered delivery from three clients,
#                    signals while no worker runs, cold-replacement replay,
#                    undeclared and mistyped requests, and the completed run.
#   nexus            The PHP and Python SDK service-call clients against the
#                    native service catalog: admission, idempotent replay,
#                    describe, cancel, deadline expiry, a workflow-bound
#                    handler, and authored caller workflows for all four
#                    PHP/Python caller and service pairs, each invoking its
#                    service once across a cold replay (Server #1746). The CLI
#                    describes the same calls.
#   migration        The upgrade from the previous release: it writes a PostgreSQL
#                    database through the SDKs and `dw` of its time, stops, and
#                    the release under test starts on it. The new SDKs and `dw`
#                    then resume, signal, query and complete the runs that the
#                    old ones left waiting.
#                    Workflow polls must claim again within 30 s of the upgraded
#                    server becoming ready. The CLI reads the runs unchanged.
#
# Every scope also reads its runs through Waterline, which the native image
# serves itself (DW_WATERLINE_ENABLED): signed in with an operator runtime
# credential, and with the read-only viewer token.
#
# Every artifact is a published one at an exact version: the native image by
# digest, durable-workflow/sdk from Packagist, durable-workflow from PyPI, and
# the `dw` binary from the durable-workflow/cli GitHub release, checked against
# that release's SHA256SUMS. Required environment: DW_SERVER_VERSION,
# DW_SERVER_IMAGE, DW_PHP_SDK_VERSION, DW_PYTHON_SDK_VERSION, DW_CLI_VERSION.
# The migration scope also needs the previous release: DW_PREVIOUS_SERVER_IMAGE by
# digest, DW_PREVIOUS_PHP_SDK_VERSION, DW_PREVIOUS_PYTHON_SDK_VERSION and
# DW_PREVIOUS_CLI_VERSION.
#
# The result is <DIR>/<scope>-result.json. The command exits non-zero when any
# check fails.
set -euo pipefail

usage() { sed -n '2,42p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }
[[ $# == 4 && "$1" == --scope && "$3" == --result-dir ]] || [[ $# == 2 && "$1" == --cleanup ]] || usage
mode="$1"
if [[ "$mode" == --scope ]]; then
  scope="$2"
  case "$scope" in signals-queries|nexus|migration) ;; *) usage ;; esac
  result_arg="$4"
else
  scope=""
  result_arg="$2"
fi
mkdir -p "$result_arg"
result_dir="$(cd "$result_arg" && pwd)"
# The probe runs as uid 1000, which need not be the caller's uid.
chmod a+rwx "$result_dir"
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
run_id="${DW_JOB_RESOURCE_PREFIX:-${GITHUB_RUN_ID:-$(date -u +%s)}-${GITHUB_RUN_ATTEMPT:-$$}-${GITHUB_JOB:-native-sdk}}"
resource="dw-native-sdk-${run_id}"
postgres_image="${DW_NATIVE_SDK_POSTGRES_IMAGE:-postgres@sha256:3645570cccdfa447589da9f57dd740faa29b30938e861289a5574b6ca6b03826}"
digest='@sha256:[0-9a-f]{64}$'

cleanup() {
  local status=$?
  if [[ "$mode" != --cleanup ]]; then
    for name in server source postgres; do
      docker logs "$resource-$name" > "$result_dir/$name.log" 2>&1 || true
    done
  fi
  docker rm -f -v "$resource-probe" "$resource-server" "$resource-source" \
    "$resource-postgres" >/dev/null 2>&1 || true
  docker image rm "$resource-probe:qualification" "$resource-probe:previous" >/dev/null 2>&1 || true
  docker network rm "$resource" >/dev/null 2>&1 || true
  exit "$status"
}
if [[ "$mode" == --cleanup ]]; then cleanup; fi
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

versions=(DW_SERVER_VERSION DW_PHP_SDK_VERSION DW_PYTHON_SDK_VERSION DW_CLI_VERSION)
[[ "$scope" != migration ]] || versions+=(DW_PREVIOUS_PHP_SDK_VERSION DW_PREVIOUS_PYTHON_SDK_VERSION DW_PREVIOUS_CLI_VERSION)
for variable in "${versions[@]}"; do
  [[ "${!variable:-}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { printf '%s must be an exact version.\n' "$variable" >&2; exit 2; }
done
[[ "${DW_SERVER_IMAGE:-}" =~ ^ghcr\.io/durable-workflow/server$digest ]] \
  || { printf '%s\n' 'DW_SERVER_IMAGE must be ghcr.io/durable-workflow/server@sha256:<digest>.' >&2; exit 2; }
if [[ "$scope" == migration ]]; then
  [[ "${DW_PREVIOUS_SERVER_IMAGE:-}" =~ ^ghcr\.io/durable-workflow/server$digest ]] \
    || { printf '%s\n' 'DW_PREVIOUS_SERVER_IMAGE must be ghcr.io/durable-workflow/server@sha256:<digest>.' >&2; exit 2; }
fi

release_of() { docker inspect --format '{{ index .Config.Labels "dev.durable-workflow.release.tag" }}' "$1" 2>/dev/null || true; }
docker pull -q "$DW_SERVER_IMAGE" >/dev/null
release="$(release_of "$DW_SERVER_IMAGE")"
if [[ "$release" != "$DW_SERVER_VERSION" || "$release" != 3.* ]]; then
  printf 'DW_SERVER_IMAGE is release %s, not the native release %s.\n' "${release:-unlabelled}" "$DW_SERVER_VERSION" >&2
  exit 1
fi

context="$(mktemp -d)"
cp "$repo_root/scripts/ci/bootstrap-patched-pip.sh" "$repo_root/scripts/ci/blocked_roots.py" \
  "$repo_root"/scripts/conformance/native-sdk-* "$context/"
build_probe() { # tag PHP-SDK Python-SDK dw
  docker build --quiet --tag "$resource-probe:$1" \
    --file "$context/native-sdk-published-artifacts.Dockerfile" \
    --build-arg PHP_SDK_VERSION="$2" --build-arg PYTHON_SDK_VERSION="$3" --build-arg CLI_VERSION="$4" \
    "$context" >/dev/null
}
build_probe qualification "$DW_PHP_SDK_VERSION" "$DW_PYTHON_SDK_VERSION" "$DW_CLI_VERSION"
if [[ "$scope" == migration ]]; then
  build_probe previous "$DW_PREVIOUS_PHP_SDK_VERSION" "$DW_PREVIOUS_PYTHON_SDK_VERSION" "$DW_PREVIOUS_CLI_VERSION"
fi
rm -rf "$context"
docker network create "$resource" >/dev/null

# Wait for GET /api/ready on a server container. The native image has no curl;
# bash reads the port directly.
ready() {
  local container="$1" probe
  probe='exec 3<>/dev/tcp/127.0.0.1/8080 && printf "GET /api/ready HTTP/1.0\r\nHost: localhost\r\n\r\n" >&3 && cat <&3'
  for _ in $(seq 1 90); do
    if response="$(docker exec "$container" bash -c "$probe" 2>/dev/null)" && [[ "$response" == "HTTP/1."?" 200"* ]]; then
      return 0
    fi
    sleep 1
  done
  printf '%s did not become ready.\n' "$container" >&2
  docker logs "$container" 2>&1 | tail -40 >&2
  return 1
}

# Run one probe scope against a server URL, with the SDKs of the probe image's tag.
probe() { # tag URL scope...
  docker run --rm --init --name "$resource-probe" --network "$resource" --cpus=2 --memory=2g \
    --volume "$result_dir:/result" \
    -e DW_NATIVE_SERVER_URL="$2" -e DW_NATIVE_AUTH_TOKEN=dev-token -e DW_NATIVE_RESULT_DIR=/result \
    -e DW_NATIVE_VIEWER_TOKEN="$viewer_token" -e DW_NATIVE_WATERLINE_PATH=/waterline \
    -e DW_SERVER_VERSION -e DW_SERVER_IMAGE -e DW_PREVIOUS_SERVER_IMAGE \
    -e PYTHONUNBUFFERED=1 \
    "$resource-probe:$1" python3 /fixtures/native-sdk-published-artifacts.py "${@:3}"
}

native_env=(-e DW_AUTH_DRIVER=token -e DW_AUTH_TOKEN=dev-token -e DW_SERVER_KEY="base64:$(head -c 32 /dev/urandom | base64)")
# The release under test also serves Waterline, accepts a read-only viewer
# token, and keeps runtime credentials, so the probe can issue an operator
# credential. No role token is set, so DW_AUTH_TOKEN keeps its full access.
viewer_token="viewer-$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')"
target_env=("${native_env[@]}" -e DW_VIEWER_TOKEN="$viewer_token" -e DW_RUNTIME_CREDENTIALS_ENABLED=true
            -e DW_WATERLINE_ENABLED=true -e DW_WATERLINE_COOKIE_SECURE=false)

start_postgres() {
  docker rm -f -v "$resource-postgres" >/dev/null 2>&1 || true
  docker run -d --name "$resource-postgres" --network "$resource" --network-alias postgres -e POSTGRES_USER=workflow \
    -e POSTGRES_PASSWORD=workflow -e POSTGRES_DB=durable_workflow "$postgres_image" >/dev/null
  for _ in $(seq 1 60); do
    docker exec "$resource-postgres" pg_isready -h 127.0.0.1 -U workflow -d durable_workflow >/dev/null 2>&1 && return 0
    sleep 1
  done
  return 1
}
# schema-bootstrap refuses with storage_unavailable while PostgreSQL is still
# settling after pg_isready; the command is idempotent, so retry it.
bootstrap_schema() {
  local output="$1"; shift
  for attempt in $(seq 1 10); do
    docker run --rm --network "$resource" "${postgres[@]}" "$@" schema-bootstrap > "$output" 2>> "$output.err" && return 0
    echo "schema-bootstrap attempt $attempt failed; retrying" >&2
    sleep 3
  done
  cat "$output.err" >&2
  return 1
}
# Containers reach each other by short aliases: the run-scoped names can pass
# the 63-character DNS label limit.
postgres=(-e DB_CONNECTION=pgsql -e DB_HOST=postgres -e DB_PORT=5432 -e DB_DATABASE=durable_workflow
          -e DB_USERNAME=workflow -e DB_PASSWORD=workflow)

if [[ "$scope" != migration ]]; then
  # PostgreSQL: SQLite serializes every writer, and the concurrent long polls
  # of four workers are not what these scopes measure.
  start_postgres
  bootstrap_schema "$result_dir/schema-bootstrap.json" "$DW_SERVER_IMAGE"
  docker run -d --init --name "$resource-server" --network "$resource" --network-alias server "${postgres[@]}" "${target_env[@]}" \
    "$DW_SERVER_IMAGE" >/dev/null
  ready "$resource-server"
  probe qualification "http://server:8080" "$scope"
  exit $?
fi

# Migration: the previous release writes the database, and the release under test
# upgrades it when it starts.
status=0
docker pull -q "$DW_PREVIOUS_SERVER_IMAGE" >/dev/null
previous="$(release_of "$DW_PREVIOUS_SERVER_IMAGE")"
start_postgres
bootstrap_schema "$result_dir/source-bootstrap.json" "$DW_PREVIOUS_SERVER_IMAGE"
docker run -d --init --name "$resource-source" --network "$resource" --network-alias source "${postgres[@]}" "${native_env[@]}" \
  "$DW_PREVIOUS_SERVER_IMAGE" >/dev/null
ready "$resource-source"
probe previous "http://source:8080" migration-seed upgrade "$previous" || status=1
docker stop -t 30 "$resource-source" >/dev/null
docker run -d --init --name "$resource-server" --network "$resource" --network-alias server "${postgres[@]}" "${target_env[@]}" \
  "$DW_SERVER_IMAGE" >/dev/null
ready "$resource-server"
probe qualification "http://server:8080" migration-verify upgrade "$previous" || status=1
exit "$status"
