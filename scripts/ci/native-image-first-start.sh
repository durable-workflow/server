#!/usr/bin/env bash
# Start the native image for the first time against the official MySQL 8.4,
# PostgreSQL 18 and PostgreSQL 17 images, as their ordinary database user, with
# the commands of docs/server-reference.md (Server #2105).
# Usage: native-image-first-start.sh <image reference> [<platform>]
#
# The commands are taken from the document between its `first-start` markers.
# Only the names of the containers, volumes and the network, the published
# port, and the registry of the database image are replaced. The names start
# with RESOURCE_SCOPE, and the workflow's always step removes them.
set -euo pipefail
shopt -s inherit_errexit
[[ "$#" = 1 || "$#" = 2 ]] || { echo "usage: $0 <image> [<platform>]" >&2; exit 2; }
image=$1
platform=${2:-}
root=$(cd "$(dirname "$0")/../.." && pwd)
prefix="${RESOURCE_SCOPE:-dw-native-local-$$}-first"
port=${FIRST_START_PORT:-18080}
registry=${FIRST_START_REGISTRY:-mirror.gcr.io/library}
work=$(mktemp -d)

trap 'rm -rf -- "$work"' EXIT

# A development build needs the opt-in, which the document doesn't mention.
# The setting changes nothing in a release build.
printf 'FROM %s\nENV DW_RUST_EXPERIMENTAL=1\n' "$image" |
  docker build ${platform:+--platform "$platform"} --pull=false -t "$prefix:image" - >/dev/null 2>&1

# commands <mysql|postgres> <database image>: the document's commands, with
# the caller's $scope in the names.
commands() {
  awk -v start="<!-- first-start:$1 -->" -v end="<!-- /first-start:$1 -->" \
    '$0==start {on=1; next} $0==end {on=0} on && !/^```/' "$root/docs/server-reference.md" |
    sed -e "s#durable-workflow-$1#$scope-$1#g" \
        -e "s#durable-workflow-server#$scope-server#g" \
        -e "s#\\(network create\\|--network\\) durable-workflow#\\1 $scope#g" \
        -e "s#127.0.0.1:8080:8080#127.0.0.1:$port:8080#g" \
        -e "s# $1:[0-9.]*\$# $registry/$2#"
}

first_start() {
  local database=$1 version=$2
  local scope="$prefix-${version//[:.]/-}"
  echo "First start on $version"
  commands "$database" "$version" > "$work/commands.sh"
  [[ "$(grep -c 'docker run' "$work/commands.sh")" = 2 ]] || { echo "the document lacks the commands for $database" >&2; return 1; }
  grep -q " $registry/$version\$" "$work/commands.sh"
  DW_SERVER_IMAGE="$prefix:image" bash -euo pipefail "$work/commands.sh" >/dev/null
  local ready=
  for _ in $(seq 1 120); do
    if curl -fsS "http://127.0.0.1:$port/api/ready" >/dev/null 2>&1; then ready=1; break; fi
    if [[ "$(docker inspect --format '{{.State.Running}}' "$scope-server")" != true ]]; then break; fi
    sleep 1
  done
  docker logs "$scope-server" > "$work/server.log" 2>&1
  if [[ -z "$ready" ]]; then
    tail -40 "$work/server.log" >&2
    return 1
  fi
  curl -fsS -H 'Authorization: Bearer dev-token' "http://127.0.0.1:$port/api/cluster/info" | jq -e '.version' >/dev/null
  # It starts again on its own tables.
  docker restart "$scope-server" >/dev/null
  for _ in $(seq 1 60); do
    if curl -fsS "http://127.0.0.1:$port/api/ready" >/dev/null 2>&1; then break; fi
    sleep 1
  done
  curl -fsS "http://127.0.0.1:$port/api/ready" >/dev/null
  if [[ "$database" = mysql ]]; then
    # Its ordinary user may not create triggers. One line says what to do.
    [[ "$(grep -c '^Warning: .*log_bin_trust_function_creators=1' "$work/server.log")" = 1 ]] || { cat "$work/server.log" >&2; return 1; }
  elif grep -q 'log_bin_trust_function_creators\|TRIGGER' "$work/server.log"; then
    cat "$work/server.log" >&2
    return 1
  fi
  docker stop --time 20 "$scope-server" "$scope-$database" >/dev/null
}

first_start mysql mysql:8.4
first_start postgres postgres:18
first_start postgres postgres:17
echo "The documented first start works on every official database image"
