#!/usr/bin/env bash
# Smoke-test one platform of the native server image (Server #325) and write
# a receipt. Usage: native-image-smoke.sh <image reference> <platform> <receipt path>
#
# Checks:
# - the image config: non-root 1000:1000, SIGTERM, port 8080, entrypoint and
#   the PHP image's /app/database and /app/storage paths;
# - that the server refuses to start without the explicit opt-in;
# - a cold start on SQLite, PostgreSQL 17 and MySQL 8.0, with /api/ready and
#   an authenticated /api/cluster/info;
# - a graceful SIGTERM stop with exit code 0;
# - the embedded Waterline UI (server#1691): with DW_WATERLINE_ENABLED the
#   page for a client-side route, its base rewritten, the strict policy and
#   no caching, the script it names as an immutable asset, and a 404 for a
#   missing asset;
# - the first start on MySQL 8.4 and PostgreSQL 17 and 18 with the commands of
#   docs/server-reference.md (native-image-first-start.sh);
# - that the takeover commands answer, refusing a missing source rather
#   than creating one.
set -euo pipefail
# A failure inside $(serve ...) must stop the run too.
shopt -s inherit_errexit
[[ "$#" = 3 ]] || { echo "usage: $0 <image> <platform> <receipt>" >&2; exit 2; }
image=$1
platform=$2
receipt=$3
mkdir -p "$(dirname "$receipt")"
probe=mirror.gcr.io/library/python@sha256:bf44cdfcb76cd3b41e879bc058fc37ec5872002ccfde7fcb765e218cde0cd79c
postgres=mirror.gcr.io/library/postgres@sha256:f1c3376c26f2609ab9f29f71f824103fe2fcd8ee0346485cb6122a4f93df6f94
# MySQL 8.0 as its multi-architecture index: linux/amd64 is the 62fb722c…
# image the Shared Server fixtures pin, linux/arm64 is 213bbfaf….
mysql=mirror.gcr.io/library/mysql@sha256:7dcddc01f13bab2f15cde676d44d01f61fc9f99fe7785e86196dfc07d358ae2b
# Every named container and the network derive from RESOURCE_SCOPE: the
# workflow sets it per run, attempt and job and removes them again in an
# always step. A local run gets its own scope.
scope_identity="${GITHUB_RUN_ID:-local}-${GITHUB_RUN_ATTEMPT:-1}-${GITHUB_JOB:-native-smoke}"
if [[ -z "${RESOURCE_SCOPE:-}" ]]; then
  RESOURCE_SCOPE="dw-native-$scope_identity-$(date -u +%Y%m%d%H%M%S)-$$"
fi
export RESOURCE_SCOPE
token=native-smoke-token
password=native-smoke-disposable-password
state=$(mktemp -d)
chmod 0777 "$state"
# The workflow's always step removes the containers and the network.
trap 'rm -rf -- "$state"' EXIT
# CI smoke-tests the pushed digest; a local build is already present.
docker image inspect "$image" >/dev/null 2>&1 || docker pull --platform "$platform" "$image" >/dev/null
docker network create "$RESOURCE_SCOPE" >/dev/null

# The image config.
config=$(docker image inspect --format '{{json .Config}}' "$image")
jq -e '.User=="1000:1000" and .StopSignal=="SIGTERM" and (.ExposedPorts|has("8080/tcp"))
  and .Entrypoint==["/usr/local/bin/durable-workflow-server"]
  and .WorkingDir=="/app" and (.Volumes|keys)==["/app/database","/app/storage"]
  and (.Env|index("DB_DATABASE=/app/database/database.sqlite")!=null)
  and (.Env|index("DW_BIND_ADDRESS=0.0.0.0:8080")!=null)
  and (.Env|index("DW_RUST_MAINTENANCE_LOOP=1")!=null)
  and ([.Env[]|select(startswith("DW_RUST_EXPERIMENTAL="))]|length)==0' <<<"$config" >/dev/null

# A release build (labelled with its native- tag, its version built in)
# starts without the opt-in; a development build refuses to start without
# DW_RUST_EXPERIMENTAL=1.
release_tag=$(docker image inspect --format '{{index .Config.Labels "dev.durable-workflow.release.tag"}}' "$image")
# A malformed label stops the smoke; a release image's server must report
# exactly its label's version (checked on every backend below).
release_version=$(bash "$(dirname "$0")/native-release-identity.sh" expect "$release_tag")
optin=()
if [[ -z "$release_version" ]]; then
  status=0
  refusal=$(docker run --rm --platform "$platform" -e DW_AUTH_TOKEN=$token "$image" 2>&1) || status=$?
  [[ "$status" != 0 ]]
  grep -q 'requires DW_RUST_EXPERIMENTAL=1' <<<"$refusal"
  optin=(-e DW_RUST_EXPERIMENTAL=1)
else
  # A release image refuses the no-authentication driver, under either name,
  # before it opens storage.
  for name in DW_AUTH_DRIVER WORKFLOW_SERVER_AUTH_DRIVER; do
    status=0
    refusal=$(docker run --rm --platform "$platform" -v "$state:/app/database" -e DW_AUTH_TOKEN=$token \
      -e "$name=none" -e DB_DATABASE=/app/database/no-auth.sqlite "$image" 2>&1) || status=$?
    [[ "$status" != 0 ]]
    grep -q 'refused in a release build' <<<"$refusal"
    [[ ! -e "$state/no-auth.sqlite" ]]
  done
fi

# GET <path> from <host> port 8080 inside the job's network, with the bearer
# token when a third argument is given; prints the body and fails on any
# non-2xx. The server answers plain HTTP on that private network.
get() {
  local host=$1 path=$2
  shift 2
  docker run --rm --network "$RESOURCE_SCOPE" --entrypoint python "$probe" -I -c '
import sys, http.client
connection = http.client.HTTPConnection(sys.argv[1], 8080, timeout=5)
headers = {"Authorization": "Bearer " + sys.argv[3]} if len(sys.argv) > 3 else {}
connection.request("GET", sys.argv[2], headers=headers)
response = connection.getresponse()
body = response.read().decode()
if not 200 <= response.status < 300:
    sys.exit("HTTP %d: %s" % (response.status, body[:200]))
print(body)
' "$host" "$path" "$@"
}

wait_ready() {
  local host=$1
  for _ in $(seq 1 60); do
    if get "$host" /api/ready >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  docker logs --tail 40 "$host" >&2 || true
  return 1
}

# Start the server on one backend, read readiness and cluster info, stop it
# with SIGTERM and require a clean exit. Prints the backend's receipt line.
serve() {
  local backend=$1; shift
  docker run -d --platform "$platform" --name "$RESOURCE_SCOPE-native-$backend" --network "$RESOURCE_SCOPE" \
    "${optin[@]}" -e DW_AUTH_TOKEN=$token "$@" "$image" >/dev/null
  wait_ready "$RESOURCE_SCOPE-native-$backend"
  local info
  info=$(get "$RESOURCE_SCOPE-native-$backend" /api/cluster/info "$token")
  bash "$(dirname "$0")/native-release-identity.sh" check "$release_tag" "$(jq -r '.version' <<<"$info")"
  started=$(date +%s)
  docker stop --time 20 "$RESOURCE_SCOPE-native-$backend" >/dev/null
  local exit_code
  exit_code=$(docker inspect --format '{{.State.ExitCode}}' "$RESOURCE_SCOPE-native-$backend")
  [[ "$exit_code" = 0 ]]
  jq -cn --arg backend "$backend" --argjson info "$info" --argjson seconds "$(( $(date +%s) - started ))" \
    '{backend:$backend, ready:true, cluster_info_keys:($info|keys|length), version:$info.version,
      sigterm_exit:0, stop_seconds:$seconds}'
}

# Prints the receipt's waterline object.
waterline() {
  docker run -d --platform "$platform" --name "$RESOURCE_SCOPE-native-waterline" --network "$RESOURCE_SCOPE" \
    "${optin[@]}" -e DW_AUTH_TOKEN=$token -e DW_WATERLINE_ENABLED=true \
    -e DB_DATABASE=/app/database/waterline.sqlite -v "$state:/app/database" "$image" >/dev/null
  wait_ready "$RESOURCE_SCOPE-native-waterline"
  local policy="default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
  local receipt
  receipt=$(docker run --rm --network "$RESOURCE_SCOPE" --entrypoint python "$probe" -I -c '
import json, re, sys, http.client
host, policy = sys.argv[1], sys.argv[2]
def get(path):
    connection = http.client.HTTPConnection(host, 8080, timeout=5)
    connection.request("GET", path)
    response = connection.getresponse()
    return response.status, response.headers, response.read().decode(errors="replace")
status, headers, page = get("/waterline/workflows")
if status != 200 or not headers.get("Content-Type", "").startswith("text/html"):
    sys.exit("Waterline page: HTTP %d %s" % (status, headers.get("Content-Type")))
if headers.get("Content-Security-Policy") != policy or headers.get("Cache-Control") != "no-store":
    sys.exit("Waterline page headers: %s" % dict(headers))
if "content=\"/waterline/\"" not in page or "=\"./" in page:
    sys.exit("Waterline page base not rewritten")
script = re.search(r"src=\"/waterline/(assets/[^\"]+\.js)\"", page).group(1)
status, headers, _ = get("/waterline/" + script)
if status != 200 or headers.get("Cache-Control") != "public, max-age=31536000, immutable" \
        or not headers.get("Content-Type", "").startswith("text/javascript"):
    sys.exit("Waterline asset %s: HTTP %d %s" % (script, status, dict(headers)))
status, _, _ = get("/waterline/assets/index-missing.js")
if status != 404:
    sys.exit("missing Waterline asset: HTTP %d" % status)
print(json.dumps({"base_path": "/waterline", "page": "served", "csp": True, "script": script}))
' "$RESOURCE_SCOPE-native-waterline" "$policy")
  docker stop --time 20 "$RESOURCE_SCOPE-native-waterline" >/dev/null
  echo "$receipt"
}

results=()
results+=("$(serve sqlite -v "$state:/app/database")")
waterline_receipt=$(waterline)

docker run -d --name "$RESOURCE_SCOPE-postgres" --network "$RESOURCE_SCOPE" \
  -e POSTGRES_USER=native -e POSTGRES_PASSWORD=$password -e POSTGRES_DB=native "$postgres" >/dev/null
until docker exec "$RESOURCE_SCOPE-postgres" pg_isready -h 127.0.0.1 -U native -d native >/dev/null 2>&1; do sleep 1; done
results+=("$(serve pgsql -e DB_CONNECTION=pgsql -e DB_HOST="$RESOURCE_SCOPE-postgres" -e DB_PORT=5432 \
  -e DB_DATABASE=native -e DB_USERNAME=native -e DB_PASSWORD=$password)")

docker run -d --name "$RESOURCE_SCOPE-mysql" --network "$RESOURCE_SCOPE" \
  -e MYSQL_ROOT_PASSWORD=$password -e MYSQL_ROOT_HOST=% -e MYSQL_DATABASE=native "$mysql" >/dev/null
until docker exec "$RESOURCE_SCOPE-mysql" mysql --protocol=TCP -h127.0.0.1 -uroot -p$password -e 'select 1' native >/dev/null 2>&1; do sleep 2; done
results+=("$(serve mysql -e DB_CONNECTION=mysql -e DB_HOST="$RESOURCE_SCOPE-mysql" -e DB_PORT=3306 \
  -e DB_DATABASE=native -e DB_USERNAME=root -e DB_PASSWORD=$password)")

# The takeover commands are present and refuse a source that does not exist,
# without creating it in the mounted state directory.
status=0
missing=$(docker run --rm --platform "$platform" -v "$state:/app/database" "${optin[@]}" \
  -e DB_CONNECTION=sqlite -e DB_DATABASE=/app/database/missing.sqlite "$image" upgrade-inspect 2>&1) || status=$?
[[ "$status" != 0 ]]
grep -qx 'upgrade_inspection_unavailable' <<<"$missing"
[[ ! -e "$state/missing.sqlite" ]]
[[ -e "$state/database.sqlite" ]]

# The documented first start on the official database images, as their
# ordinary user (Server #2105).
bash "$(dirname "$0")/native-image-first-start.sh" "$image" "$platform" >&2

digest=$(docker image inspect --format '{{.Id}}' "$image")
printf '%s\n' "${results[@]}" | jq -s --arg image "$image" --arg platform "$platform" --arg id "$digest" \
  --arg tag "$release_tag" --arg version "$release_version" --argjson waterline "$waterline_receipt" \
  '{schema:"durable-workflow.native-image-smoke.v1", image:$image, platform:$platform, image_id:$id,
    release:(if $version == "" then null else {tag:$tag, version:$version, no_auth_refused:true} end),
    config:{user:"1000:1000", stop_signal:"SIGTERM", port:8080, opt_in_required:($version == "")},
    backends:., waterline:$waterline, takeover_commands:"present"}' > "$receipt"
cat "$receipt"
