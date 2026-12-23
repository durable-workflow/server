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
#   migration        The two ways onto the native release: upgrade-takeover of a
#                    PHP 2.x SQLite database and schema-upgrade of each earlier
#                    native release's PostgreSQL database. Both go through 3.75.1,
#                    the last release that knows those databases
#                    (docs/upgrading.md). In-flight runs written through
#                    the SDKs before the upgrade resume, are signalled, queried
#                    and complete afterwards. Workflow polls must claim again
#                    within 30 s of the upgraded server becoming ready. The CLI
#                    reads the migrated runs unchanged.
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
# The migration scope also needs DW_TAKEOVER_SOURCE_IMAGE (a published PHP 2.x
# image by digest), DW_SCHEMA_SOURCE_IMAGE (one or more earlier native
# releases by digest, separated by spaces) and DW_UPGRADE_BRIDGE_IMAGE (3.75.1
# by digest).
#
# The result is <DIR>/<scope>-result.json. The command exits non-zero when any
# check fails.
set -euo pipefail

usage() { sed -n '2,44p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }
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
    for name in server source source-queue postgres; do
      docker logs "$resource-$name" > "$result_dir/$name.log" 2>&1 || true
    done
  fi
  docker rm -f -v "$resource-probe" "$resource-server" "$resource-source" "$resource-source-queue" \
    "$resource-postgres" >/dev/null 2>&1 || true
  docker image rm "$resource-probe:qualification" >/dev/null 2>&1 || true
  docker volume rm "$resource-database" "$resource-backup" >/dev/null 2>&1 || true
  docker network rm "$resource" >/dev/null 2>&1 || true
  exit "$status"
}
if [[ "$mode" == --cleanup ]]; then cleanup; fi
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

for variable in DW_SERVER_VERSION DW_PHP_SDK_VERSION DW_PYTHON_SDK_VERSION DW_CLI_VERSION; do
  [[ "${!variable:-}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { printf '%s must be an exact version.\n' "$variable" >&2; exit 2; }
done
[[ "${DW_SERVER_IMAGE:-}" =~ ^ghcr\.io/durable-workflow/server$digest ]] \
  || { printf '%s\n' 'DW_SERVER_IMAGE must be ghcr.io/durable-workflow/server@sha256:<digest>.' >&2; exit 2; }
if [[ "$scope" == migration ]]; then
  [[ "${DW_TAKEOVER_SOURCE_IMAGE:-}" =~ ^ghcr\.io/durable-workflow/server$digest ]] \
    || { printf '%s\n' 'DW_TAKEOVER_SOURCE_IMAGE must be ghcr.io/durable-workflow/server@sha256:<digest>.' >&2; exit 2; }
  [[ "${DW_UPGRADE_BRIDGE_IMAGE:-}" =~ ^ghcr\.io/durable-workflow/server$digest ]] \
    || { printf '%s\n' 'DW_UPGRADE_BRIDGE_IMAGE must be ghcr.io/durable-workflow/server@sha256:<digest>.' >&2; exit 2; }
  [[ -n "${DW_SCHEMA_SOURCE_IMAGE// /}" ]] \
    || { printf '%s\n' 'DW_SCHEMA_SOURCE_IMAGE must name at least one earlier native image.' >&2; exit 2; }
  for schema_source in $DW_SCHEMA_SOURCE_IMAGE; do
    [[ "$schema_source" =~ ^ghcr\.io/durable-workflow/server$digest ]] \
      || { printf '%s\n' 'Each DW_SCHEMA_SOURCE_IMAGE entry must be ghcr.io/durable-workflow/server@sha256:<digest>.' >&2; exit 2; }
  done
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
docker build --quiet --tag "$resource-probe:qualification" \
  --file "$context/native-sdk-published-artifacts.Dockerfile" \
  --build-arg PHP_SDK_VERSION="$DW_PHP_SDK_VERSION" --build-arg PYTHON_SDK_VERSION="$DW_PYTHON_SDK_VERSION" \
  --build-arg CLI_VERSION="$DW_CLI_VERSION" \
  "$context" >/dev/null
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

# Run one probe scope against a server URL.
probe() {
  docker run --rm --init --name "$resource-probe" --network "$resource" --cpus=2 --memory=2g \
    --volume "$result_dir:/result" \
    -e DW_NATIVE_SERVER_URL="$1" -e DW_NATIVE_AUTH_TOKEN=dev-token -e DW_NATIVE_RESULT_DIR=/result \
    -e DW_NATIVE_VIEWER_TOKEN="$viewer_token" -e DW_NATIVE_WATERLINE_PATH=/waterline \
    -e DW_SERVER_VERSION -e DW_SERVER_IMAGE -e DW_TAKEOVER_SOURCE_IMAGE -e DW_SCHEMA_SOURCE_IMAGE -e DW_CLI_VERSION \
    -e PYTHONUNBUFFERED=1 \
    "$resource-probe:qualification" python3 /fixtures/native-sdk-published-artifacts.py "${@:2}"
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
  probe "http://server:8080" "$scope"
  exit $?
fi

# Migration. Each leg ends with the native release serving the database that
# an earlier server wrote, through the documented command.
status=0
volume=(-v "$resource-database:/app/database")
sqlite=(-e DB_CONNECTION=sqlite -e DB_DATABASE=/app/database/database.sqlite)

# Leg 1: PHP 2.x SQLite database -> upgrade-takeover of 3.75.1 -> schema-upgrade.
docker pull -q "$DW_TAKEOVER_SOURCE_IMAGE" >/dev/null
docker pull -q "$DW_UPGRADE_BRIDGE_IMAGE" >/dev/null
source_release="$(release_of "$DW_TAKEOVER_SOURCE_IMAGE")"
docker volume create "$resource-database" >/dev/null
source_env=("${native_env[@]}" -e DW_TASK_DISPATCH_MODE=poll -e APP_ENV=local)
docker run --rm --network "$resource" "${volume[@]}" "${source_env[@]}" "$DW_TAKEOVER_SOURCE_IMAGE" server-bootstrap \
  > "$result_dir/takeover-source-bootstrap.log" 2>&1
docker run -d --name "$resource-source" --network "$resource" --network-alias source "${volume[@]}" "${source_env[@]}" \
  "$DW_TAKEOVER_SOURCE_IMAGE" >/dev/null
docker run -d --name "$resource-source-queue" --network "$resource" "${volume[@]}" "${source_env[@]}" \
  "$DW_TAKEOVER_SOURCE_IMAGE" php artisan queue:work --sleep=1 --tries=3 >/dev/null
ready "$resource-source"
probe "http://source:8080" migration-seed takeover "$source_release" || status=1
docker stop -t 30 "$resource-source" "$resource-source-queue" >/dev/null
docker logs "$resource-source" > "$result_dir/takeover-source.log" 2>&1 || true
docker rm -f "$resource-source" "$resource-source-queue" >/dev/null
upgrade() { docker run --rm --network "$resource" "$@"; }
queues=(-e DW_RUST_UPGRADE_QUEUE_CONNECTION=database -e DW_RUST_UPGRADE_QUEUE_DEFAULT_CONNECTION=database
        -e DW_RUST_UPGRADE_QUEUE_DEFAULT_QUEUE=default)
readonly_volume=(-v "$resource-database:/app/database:ro")
if [[ "$status" == 0 ]]; then
  upgrade "${volume[@]}" "${sqlite[@]}" "$DW_UPGRADE_BRIDGE_IMAGE" upgrade-prepare-sqlite > "$result_dir/takeover-prepare.json"
  upgrade "${readonly_volume[@]}" "${sqlite[@]}" "$DW_UPGRADE_BRIDGE_IMAGE" upgrade-inspect > "$result_dir/takeover-inspect.json"
  upgrade "${readonly_volume[@]}" "${sqlite[@]}" "${queues[@]}" "$DW_UPGRADE_BRIDGE_IMAGE" upgrade-queue-inspect \
    > "$result_dir/takeover-queue-inspect.json"
  upgrade "${readonly_volume[@]}" "${sqlite[@]}" "$DW_UPGRADE_BRIDGE_IMAGE" upgrade-fingerprint > "$result_dir/takeover-fingerprint.json"
  # The backup: a byte copy of the prepared file, fingerprinted on its own.
  docker volume create "$resource-backup" >/dev/null
  upgrade -v "$resource-database:/src:ro" -v "$resource-backup:/app/database" --entrypoint cp "$DW_UPGRADE_BRIDGE_IMAGE" \
    /src/database.sqlite /app/database/database.sqlite
  upgrade -v "$resource-backup:/app/database:ro" "${sqlite[@]}" "$DW_UPGRADE_BRIDGE_IMAGE" upgrade-fingerprint \
    > "$result_dir/takeover-backup-fingerprint.json"
  fingerprint="$(grep -o 'sha256:[0-9a-f]\{64\}' "$result_dir/takeover-backup-fingerprint.json" | head -n 1)"
  if [[ -z "$fingerprint" || "$fingerprint" != "$(grep -o 'sha256:[0-9a-f]\{64\}' "$result_dir/takeover-fingerprint.json" | head -n 1)" ]]; then
    printf '%s\n' 'The backup fingerprint does not match the source.' >&2
    exit 1
  fi
  upgrade "${volume[@]}" "${sqlite[@]}" "${queues[@]}" -e DW_UPGRADE_BACKUP_FINGERPRINT="$fingerprint" \
    "$DW_UPGRADE_BRIDGE_IMAGE" upgrade-takeover > "$result_dir/takeover.json"
  upgrade "${volume[@]}" "${sqlite[@]}" "$DW_SERVER_IMAGE" schema-upgrade > "$result_dir/takeover-schema-upgrade.json"
  docker run -d --init --name "$resource-server" --network "$resource" --network-alias server "${volume[@]}" "${sqlite[@]}" "${target_env[@]}" \
    "$DW_SERVER_IMAGE" >/dev/null
  ready "$resource-server"
  probe "http://server:8080" migration-verify takeover "$source_release" || status=1
  docker stop -t 30 "$resource-server" >/dev/null
  docker logs "$resource-server" > "$result_dir/takeover-native.log" 2>&1 || true
  docker rm -f "$resource-server" >/dev/null
  # The ownership fence: the PHP release refuses the database native now owns.
  if docker run --rm --network "$resource" "${volume[@]}" "${source_env[@]}" --entrypoint php \
       "$DW_TAKEOVER_SOURCE_IMAGE" artisan server:assert-php-database > "$result_dir/takeover-php-refusal.log" 2>&1; then
    printf '%s\n' '{"php_refused_converted_database": false}' > "$result_dir/takeover-php-refusal.json"
    status=1
  else
    printf '%s\n' '{"php_refused_converted_database": true}' > "$result_dir/takeover-php-refusal.json"
  fi
fi
docker volume rm "$resource-database" "$resource-backup" >/dev/null 2>&1 || true

# Leg 2: earlier native releases -> schema-upgrade (docs/upgrading.md),
# on PostgreSQL, once for each image in DW_SCHEMA_SOURCE_IMAGE.
for schema_source in $DW_SCHEMA_SOURCE_IMAGE; do
  docker pull -q "$schema_source" >/dev/null
  schema_release="$(release_of "$schema_source")"
  leg="schema-upgrade-${schema_release//./-}"
  docker rm -f "$resource-server" >/dev/null 2>&1 || true
  start_postgres
  bootstrap_schema "$result_dir/$leg-source-bootstrap.json" -e DW_RUST_EXPERIMENTAL=1 "$schema_source"
  docker run -d --init --name "$resource-source" --network "$resource" --network-alias source "${postgres[@]}" "${native_env[@]}" \
    "$schema_source" >/dev/null
  ready "$resource-source"
  probe "http://source:8080" migration-seed "$leg" "$schema_release" || status=1
  docker stop -t 30 "$resource-source" >/dev/null
  docker logs "$resource-source" > "$result_dir/$leg-source.log" 2>&1 || true
  docker rm -f "$resource-source" >/dev/null
  # The current release refuses the earlier schema until it is upgraded.
  docker run -d --init --name "$resource-server" --network "$resource" --network-alias server "${postgres[@]}" "${native_env[@]}" "$DW_SERVER_IMAGE" >/dev/null
  for _ in $(seq 1 30); do [[ "$(docker inspect --format '{{.State.Running}}' "$resource-server")" == false ]] && break; sleep 1; done
  docker logs "$resource-server" > "$result_dir/$leg-refusal.log" 2>&1 || true
  docker rm -f "$resource-server" >/dev/null
  if ! grep -Eq 'native_schema_(upgrade_required|too_old)' "$result_dir/$leg-refusal.log"; then
    printf 'The current release did not refuse the %s schema.\n' "$schema_release" >&2
    status=1
  fi
  upgrade "${postgres[@]}" "$DW_UPGRADE_BRIDGE_IMAGE" schema-upgrade > "$result_dir/$leg-bridge.json"
  upgrade "${postgres[@]}" "$DW_SERVER_IMAGE" schema-upgrade > "$result_dir/$leg.json"
  docker run -d --init --name "$resource-server" --network "$resource" --network-alias server "${postgres[@]}" "${target_env[@]}" "$DW_SERVER_IMAGE" >/dev/null
  ready "$resource-server"
  probe "http://server:8080" migration-verify "$leg" "$schema_release" || status=1
  docker logs "$resource-server" > "$result_dir/$leg-native.log" 2>&1 || true
  docker rm -f "$resource-server" >/dev/null
done
exit "$status"
