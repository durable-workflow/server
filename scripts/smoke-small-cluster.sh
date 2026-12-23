#!/usr/bin/env bash
# Small-cluster smoke for the Native Server (docker-compose.small-cluster.yml):
# two replicas on one MySQL or PostgreSQL database behind a load balancer.
#
# For each database it registers a worker and starts a workflow through the
# load balancer, polls the workflow task on server-a and completes it on
# server-b, so task leases need no sticky sessions.
#
# Rolling mode: when DW_SMALL_CLUSTER_PREDECESSOR_IMAGE is set, both replicas
# start on that image. The smoke then replaces server-a with
# DW_SMALL_CLUSTER_IMAGE and runs a task across the mixed pair, then replaces
# server-b and runs a second task the other way. The pair must share a schema
# (patch releases within one Native minor line); a schema-changing release is a
# stop-the-world upgrade and its replica stays unready here.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
COMPOSE_FILE="${DW_SMALL_CLUSTER_COMPOSE_FILE:-$ROOT_DIR/docker-compose.small-cluster.yml}"
DATABASES="${DW_SMALL_CLUSTER_DATABASES:-mysql,pgsql}"
TOKEN="${DW_AUTH_TOKEN:-small-cluster-token}"
WORKER_ID="${DW_SMALL_CLUSTER_WORKER_ID:-small-cluster-worker}"
TASK_QUEUE="${DW_SMALL_CLUSTER_TASK_QUEUE:-small-cluster}"
WORKFLOW_TYPE="${DW_SMALL_CLUSTER_WORKFLOW_TYPE:-small.cluster.workflow}"
CURL_IMAGE="${DW_SMALL_CLUSTER_CURL_IMAGE:-curlimages/curl@sha256:d9b4541e214bcd85196d6e92e2753ac6d0ea699f0af5741f8c6cccbfcf00ef4b}"
JSON_HEADER="Content-Type: application/json"
NAMESPACE_HEADER="X-Namespace: default"
CONTROL_PLANE_HEADER="X-Durable-Workflow-Control-Plane-Version: 2"
WORKER_PROTOCOL_HEADER="X-Durable-Workflow-Protocol-Version: 1.20"
OUTPUT_DIR="${DW_SMALL_CLUSTER_OUTPUT_DIR:-$(mktemp -d "${TMPDIR:-/tmp}/dw-small-cluster.XXXXXX")}"
# Without DW_SMALL_CLUSTER_IMAGE, smoke docker-compose.published.yml's default
# release, pulled from GHCR (same digests as the Docker Hub tag users copy).
if [[ -z "${DW_SMALL_CLUSTER_IMAGE:-}" ]]; then
  default_version="$(sed -n 's/^x-server-image: &server-image \${DW_SERVER_IMAGE:-durableworkflow\/server:\([0-9.]*\)}$/\1/p' "$ROOT_DIR/docker-compose.published.yml")"
  DW_SMALL_CLUSTER_IMAGE="${default_version:+ghcr.io/durable-workflow/server:$default_version}"
fi
: "${DW_SMALL_CLUSTER_IMAGE:?Set DW_SMALL_CLUSTER_IMAGE to the Native Server image to smoke}"
PREDECESSOR_IMAGE="${DW_SMALL_CLUSTER_PREDECESSOR_IMAGE:-}"
SUCCESSOR_IMAGE="$DW_SMALL_CLUSTER_IMAGE"
export DW_SMALL_CLUSTER_IMAGE
mkdir -p "$OUTPUT_DIR"

# node_url SERVICE: services talk plain HTTP on the private Compose network,
# which publishes no ports.
node_url() {
  local service="$1"
  printf 'http://%s:8080' "$service" # NOSONAR
}

normalize_project() {
  local name="$1"
  printf '%s' "$name" | tr -c '[:alnum:]_-' '-'
}

json_value() {
  local file="$1" path="$2"
  python3 - "$file" "$path" <<'PY'
import json
import sys

value = json.load(open(sys.argv[1], encoding="utf-8"))
for part in sys.argv[2].split("."):
    if part == "":
        continue
    value = value[int(part)] if isinstance(value, list) else (value or {}).get(part)
if value is None:
    print("")
elif isinstance(value, bool):
    print("true" if value else "false")
else:
    print(value)
PY
}

# curl_json OUTPUT [EXPECTED_STATUS] CURL_ARGS... runs curl on the cluster
# network, saves the body and fails unless the status matches (default 2xx).
curl_json() {
  local output="$1" expected="2xx" response status
  shift
  if [[ "${1:-}" =~ ^[0-9]{3}$ ]]; then
    expected="$1"
    shift
  fi
  response="$(docker run --rm --network "$DW_SMALL_CLUSTER_NETWORK" "$CURL_IMAGE" \
    -sS --max-time 30 -w $'\n%{http_code}' "$@")" || {
    echo "curl failed: $*" >&2
    return 1
  }
  status="${response##*$'\n'}"
  printf '%s\n' "${response%$'\n'*}" >"$output"
  if [[ "$expected" == 2xx && ! "$status" =~ ^2[0-9][0-9]$ ]] \
    || [[ "$expected" != 2xx && "$status" != "$expected" ]]; then
    echo "Expected HTTP ${expected}, received ${status}: curl $*" >&2
    cat "$output" >&2
    return 1
  fi
  cat "$output"
  echo
}

curl_json_with_retry() {
  local attempt
  for attempt in $(seq 1 90); do
    if curl_json "$@" 2>/dev/null; then
      return 0
    fi
    sleep 1
  done
  curl_json "$@"
}

run_database_smoke() {
  local database="$1"
  local db_port=3306
  local lb_url
  lb_url="$(node_url load-balancer)"
  local stamp

  if [[ "$database" = pgsql ]]; then
    db_port=5432
  fi
  # Global, so the EXIT trap still sees it after a failure inside this function.
  project="$(normalize_project "${DW_SMALL_CLUSTER_COMPOSE_PROJECT:-dw-small-cluster-${GITHUB_RUN_ID:-local}-${GITHUB_RUN_ATTEMPT:-1}-${GITHUB_JOB:-smoke}}-${database}")"
  stamp="$(date +%s)"

  export DW_SMALL_CLUSTER_DB="$database"
  export DW_SMALL_CLUSTER_DB_HOST="$database"
  export DW_SMALL_CLUSTER_DB_PORT="$db_port"
  export DW_SMALL_CLUSTER_LB_PORT="${DW_SMALL_CLUSTER_LB_PORT:-18086}"
  export DW_SMALL_CLUSTER_SERVER_A_PORT="${DW_SMALL_CLUSTER_SERVER_A_PORT:-18084}"
  export DW_SMALL_CLUSTER_SERVER_B_PORT="${DW_SMALL_CLUSTER_SERVER_B_PORT:-18085}"
  export DW_SMALL_CLUSTER_NETWORK="${project}_default"
  export DW_AUTH_TOKEN="$TOKEN"
  if [[ -n "$PREDECESSOR_IMAGE" ]]; then
    export DW_SMALL_CLUSTER_SERVER_A_IMAGE="$PREDECESSOR_IMAGE"
    export DW_SMALL_CLUSTER_SERVER_B_IMAGE="$PREDECESSOR_IMAGE"
  else
    export DW_SMALL_CLUSTER_SERVER_A_IMAGE="$SUCCESSOR_IMAGE"
    export DW_SMALL_CLUSTER_SERVER_B_IMAGE="$SUCCESSOR_IMAGE"
  fi

  compose() {
    docker compose -p "$project" --profile "$database" -f "$COMPOSE_FILE" "$@"
  }
  cleanup() {
    compose down -v --remove-orphans >/dev/null 2>&1 || true
  }
  diagnostics() {
    compose ps -a >&2 || true
    compose logs --no-color --tail 80 >&2 || true
  }
  trap 'diagnostics; cleanup' ERR
  trap cleanup EXIT

  echo "Small cluster smoke"
  echo "  database: $database"
  echo "  project: $project"
  echo "  image: $SUCCESSOR_IMAGE"
  if [[ -n "$PREDECESSOR_IMAGE" ]]; then
    echo "  rolling from: $PREDECESSOR_IMAGE"
  fi

  compose up -d --wait --wait-timeout 300

  # A task's lease travels between replicas: poll on one, complete on the other.
  # cross_node LABEL POLL_NODE COMPLETE_NODE
  cross_node() {
    local label="$1" poll_node="$2" complete_node="$3"
    local workflow_id="wf-small-cluster-${database}-${label}-${stamp}"
    local prefix="$OUTPUT_DIR/${database}-${label}"
    local task_id lease_owner attempt

    # The synthetic worker does not heartbeat, so register it again per task.
    curl_json "$prefix-register.json" \
      -X POST "${lb_url}/api/worker/register" \
      -H "Authorization: Bearer ${TOKEN}" -H "$JSON_HEADER" \
      -H "$NAMESPACE_HEADER" -H "$WORKER_PROTOCOL_HEADER" \
      -d "{\"worker_id\":\"${WORKER_ID}-${database}\",\"task_queue\":\"${TASK_QUEUE}\",\"runtime\":\"python\",\"supported_workflow_types\":[\"${WORKFLOW_TYPE}\"],\"capability_manifest\":{\"local_activities\":{\"supported\":false},\"worker_sessions\":{\"supported\":false},\"sticky_execution\":{\"supported\":false}}}" >/dev/null
    curl_json "$prefix-start.json" \
      -X POST "${lb_url}/api/workflows" \
      -H "Authorization: Bearer ${TOKEN}" -H "$JSON_HEADER" \
      -H "$NAMESPACE_HEADER" -H "$CONTROL_PLANE_HEADER" \
      -d "{\"workflow_id\":\"${workflow_id}\",\"workflow_type\":\"${WORKFLOW_TYPE}\",\"task_queue\":\"${TASK_QUEUE}\",\"input\":[\"Ada\"]}"
    curl_json "$prefix-poll.json" \
      -X POST "$(node_url "$poll_node")/api/worker/workflow-tasks/poll" \
      -H "Authorization: Bearer ${TOKEN}" -H "$JSON_HEADER" \
      -H "$NAMESPACE_HEADER" -H "$WORKER_PROTOCOL_HEADER" \
      -d "{\"worker_id\":\"${WORKER_ID}-${database}\",\"task_queue\":\"${TASK_QUEUE}\"}"
    task_id="$(json_value "$prefix-poll.json" task.task_id)"
    lease_owner="$(json_value "$prefix-poll.json" task.lease_owner)"
    attempt="$(json_value "$prefix-poll.json" task.workflow_task_attempt)"
    if [[ -z "$task_id" || -z "$lease_owner" || -z "$attempt" ]]; then
      echo "Poll through ${poll_node} did not return a workflow task." >&2
      return 1
    fi
    # Native accepts no JSON result: complete with the run's own Avro input,
    # and prove the lease with the worker's registration token.
    curl_json "$prefix-complete.json" \
      -X POST "$(node_url "$complete_node")/api/worker/workflow-tasks/${task_id}/complete" \
      -H "Authorization: Bearer ${TOKEN}" -H "$JSON_HEADER" \
      -H "$NAMESPACE_HEADER" -H "$WORKER_PROTOCOL_HEADER" \
      -d "$(python3 - "$prefix-poll.json" "$prefix-register.json" <<'PY'
import json
import sys

task = json.load(open(sys.argv[1], encoding="utf-8"))["task"]
registration = json.load(open(sys.argv[2], encoding="utf-8"))
command = {"type": "complete_workflow"}
if isinstance(task.get("arguments"), dict) and task["arguments"].get("codec") == "avro":
    command["result"] = task["arguments"]
payload = {
    "lease_owner": task["lease_owner"],
    "workflow_task_attempt": task["workflow_task_attempt"],
    "commands": [command],
}
if registration.get("registration_token"):
    payload["registration_token"] = registration["registration_token"]
print(json.dumps(payload))
PY
)"
    curl_json "$prefix-show-run.json" \
      -H "Authorization: Bearer ${TOKEN}" -H "$NAMESPACE_HEADER" \
      -H "$CONTROL_PLANE_HEADER" \
      "${lb_url}/api/workflows/${workflow_id}/runs/$(json_value "$prefix-start.json" run_id)"
    python3 - "$prefix" "$workflow_id" <<'PY'
import json
import sys

prefix, workflow_id = sys.argv[1:3]
read = lambda name: json.load(open(f"{prefix}-{name}.json", encoding="utf-8"))
started, polled, completed, show_run = read("start"), read("poll"), read("complete"), read("show-run")
assert started.get("workflow_id") == workflow_id, started
assert polled.get("task", {}).get("workflow_id") == workflow_id, polled
assert polled["task"].get("run_id") == started.get("run_id"), polled
assert completed.get("recorded") is True, completed
assert completed.get("run_status") == "completed", completed
assert show_run.get("status") == "completed", show_run
PY
  }

  # node_version NODE prints the version GET /api/cluster/info reports.
  node_version() {
    local node="$1"
    curl_json_with_retry "$OUTPUT_DIR/${database}-${node}-cluster.json" \
      -H "Authorization: Bearer ${TOKEN}" "$(node_url "$node")/api/cluster/info" >/dev/null
    python3 - "$OUTPUT_DIR/${database}-${node}-cluster.json" "$node" <<'PY'
import json
import sys

cluster = json.load(open(sys.argv[1], encoding="utf-8"))
assert cluster.get("server_id") == sys.argv[2], cluster
assert cluster.get("version"), cluster
print(cluster["version"])
PY
  }

  curl_json_with_retry "$OUTPUT_DIR/${database}-health.json" "${lb_url}/api/health"
  curl_json_with_retry "$OUTPUT_DIR/${database}-ready.json" "${lb_url}/api/ready"
  curl_json_with_retry "$OUTPUT_DIR/${database}-cluster.json" \
    -H "Authorization: Bearer ${TOKEN}" "${lb_url}/api/cluster/info"
  curl_json "$OUTPUT_DIR/${database}-register.json" \
    -X POST "${lb_url}/api/worker/register" \
    -H "Authorization: Bearer ${TOKEN}" -H "$JSON_HEADER" \
    -H "$NAMESPACE_HEADER" -H "$WORKER_PROTOCOL_HEADER" \
    -d "{\"worker_id\":\"${WORKER_ID}-${database}\",\"task_queue\":\"${TASK_QUEUE}\",\"runtime\":\"python\",\"supported_workflow_types\":[\"${WORKFLOW_TYPE}\"],\"capability_manifest\":{\"local_activities\":{\"supported\":false},\"worker_sessions\":{\"supported\":false},\"sticky_execution\":{\"supported\":false}}}"

  # Message-stream diagnostics are written through one replica and read back
  # through the load balancer.
  local stream_workflow="wf-small-cluster-${database}-stream-${stamp}"
  curl_json "$OUTPUT_DIR/${database}-stream-start.json" \
    -X POST "${lb_url}/api/workflows" \
    -H "Authorization: Bearer ${TOKEN}" -H "$JSON_HEADER" \
    -H "$NAMESPACE_HEADER" -H "$CONTROL_PLANE_HEADER" \
    -d "{\"workflow_id\":\"${stream_workflow}\",\"workflow_type\":\"${WORKFLOW_TYPE}\",\"task_queue\":\"${TASK_QUEUE}-streams\",\"input\":[]}"
  curl_json "$OUTPUT_DIR/${database}-message-stream-malformed.json" 422 \
    -X POST "$(node_url server-a)/api/workflows/${stream_workflow}/message-streams/orders/messages" \
    -H "Authorization: Bearer ${TOKEN}" -H "$JSON_HEADER" \
    -H "$NAMESPACE_HEADER" -H "$CONTROL_PLANE_HEADER" \
    -d "{\"message_id\":\"$(printf '%0192d' 0 | tr 0 a)\",\"input\":[]}"
  curl_json "$OUTPUT_DIR/${database}-message-stream-diagnostics.json" \
    -H "Authorization: Bearer ${TOKEN}" -H "$NAMESPACE_HEADER" \
    -H "$CONTROL_PLANE_HEADER" \
    "$(node_url server-b)/api/workflows/${stream_workflow}/message-streams/orders"

  python3 - "$OUTPUT_DIR/${database}" <<'PY'
import json
import sys

prefix = sys.argv[1]
read = lambda name: json.load(open(f"{prefix}-{name}.json", encoding="utf-8"))
health, ready, cluster, registered = read("health"), read("ready"), read("cluster"), read("register")
malformed, message_stream = read("message-stream-malformed"), read("message-stream-diagnostics")
assert health.get("status") == "serving", health
assert ready.get("status") == "ready", ready
assert cluster.get("version"), cluster
assert cluster.get("server_id") in {"server-a", "server-b"}, cluster
assert registered.get("registered") is True, registered
assert malformed.get("reason") == "validation_failed", malformed
stream = message_stream.get("stream", {})
diagnostic_id = stream.get("last_input_message_id", "")
assert stream.get("malformed_count") == 1, message_stream
assert diagnostic_id.startswith("sha256:"), message_stream
assert len(diagnostic_id) <= 191, message_stream
PY

  if [[ -z "$PREDECESSOR_IMAGE" ]]; then
    cross_node a-to-b server-a server-b
    cross_node b-to-a server-b server-a
  else
    local before after
    before="$(node_version server-a)"
    [[ "$before" = "$(node_version server-b)" ]]
    cross_node before server-a server-b

    # Replace server-a; the load balancer keeps serving through server-b.
    export DW_SMALL_CLUSTER_SERVER_A_IMAGE="$SUCCESSOR_IMAGE"
    compose up -d --wait --wait-timeout 180 --no-deps server-a
    after="$(node_version server-a)"
    if [[ "$after" = "$before" ]]; then
      echo "server-a still reports ${before} after its replacement." >&2
      return 1
    fi
    [[ "$(node_version server-b)" = "$before" ]]
    echo "Mixed pair: server-a ${after}, server-b ${before}"
    cross_node mixed-new-to-old server-a server-b
    cross_node mixed-old-to-new server-b server-a

    export DW_SMALL_CLUSTER_SERVER_B_IMAGE="$SUCCESSOR_IMAGE"
    compose up -d --wait --wait-timeout 180 --no-deps server-b
    [[ "$(node_version server-b)" = "$after" ]]
    cross_node after server-b server-a
    echo "Rolling replacement ${before} -> ${after} passed for ${database}"
  fi

  echo "Small cluster smoke passed for ${database}"
  trap - ERR
  cleanup
  trap - EXIT
}

IFS=',' read -r -a database_list <<<"$DATABASES"
for database in "${database_list[@]}"; do
  case "$database" in
    mysql|pgsql) run_database_smoke "$database" ;;
    *)
      echo "Unsupported DW_SMALL_CLUSTER_DATABASES entry: $database" >&2
      echo "Expected comma-separated entries from: mysql,pgsql" >&2
      exit 2
      ;;
  esac
done
