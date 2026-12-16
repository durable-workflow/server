#!/usr/bin/env bash
# docker-workflow-isolation: transitive-scripts-run-remotely
#
# Controller for the Vultr multi-replica chaos soak (Server #1858): creates one
# disposable Vultr VM, locks SSH to the runner's public IPv4, runs
# scripts/perf/vultr_soak_remote.py (2 Native Server replicas against shared
# PostgreSQL and/or MySQL with rolling SIGKILL restarts), copies artifacts to
# build/soak-chaos, and deletes the VM in its exit trap with verified absence.
#
#   run-vultr-soak-chaos.sh [soak]    provision, soak, tear down
#   run-vultr-soak-chaos.sh cleanup   delete leftover soak VMs
#
# DW_SOAK_DRY_RUN=1 makes no Vultr call: prints the cost plan, API sequence,
# remote command, and verified cleanup steps.
set -Eeuo pipefail

MODE="${1:-soak}"
API_BASE="${VULTR_API_BASE:-https://api.vultr.com/v2}"
REGION="${VULTR_PERF_REGION:-ewr}"
VM_PLAN="${DW_SOAK_PLAN:-vhp-4c-8gb-amd}"
OS_ID="${VULTR_PERF_OS_ID:-2284}"
DRY_RUN="${DW_SOAK_DRY_RUN:-0}"
MAX_VM_MINUTES="${DW_SOAK_MAX_VM_MINUTES:-90}"
MAX_SPEND_USD="${DW_SOAK_MAX_SPEND_USD:-0.25}"
BACKENDS="${DW_SOAK_BACKENDS:-pgsql,mysql}"
DURATION_SECONDS="${DW_SOAK_DURATION_SECONDS:-180}"
DRAIN_SECONDS="${DW_SOAK_DRAIN_SECONDS:-90}"
CONCURRENCY="${DW_SOAK_CONCURRENCY:-4}"
RESTART_INTERVAL="${DW_SOAK_RESTART_INTERVAL:-35}"
MAX_MEMORY_MB="${DW_SOAK_MAX_MEMORY_MB:-256}"
SERVER_REF="${DW_SOAK_SERVER_REF:-}"
SERVER_IMAGE="${DW_SOAK_SERVER_IMAGE:-}"
ARTIFACT_DIR="${DW_SOAK_ARTIFACT_DIR:-build/soak-chaos}"
LABEL_PREFIX="dw-soak-chaos"
SSH_USER="perf"
JOB_TIMEOUT_MINUTES="${DW_SOAK_JOB_TIMEOUT_MINUTES:-120}"
TEARDOWN_MINUTES=10
COPY_MINUTES=3
JOB_MARGIN_MINUTES=10
SCRIPT_START="$(date -u +%s)"

: "${GITHUB_RUN_ID:?GITHUB_RUN_ID is required}"
: "${GITHUB_RUN_ATTEMPT:?GITHUB_RUN_ATTEMPT is required}"
RUN_LABEL="$LABEL_PREFIX-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"

hourly_price() {
  case "$1" in
    vhp-2c-4gb-amd) echo 0.036 ;;
    vhp-4c-8gb-amd) echo 0.071 ;;
    *) return 1 ;;
  esac
}

fail_input() {
  echo "$1" >&2
  exit 2
}

if [[ "$MODE" != soak && "$MODE" != cleanup ]]; then
  fail_input "Usage: $0 [soak|cleanup]"
fi
if [[ "$DRY_RUN" != 0 && "$DRY_RUN" != 1 ]]; then
  fail_input "DW_SOAK_DRY_RUN must be 0 or 1."
fi
if [[ "$DRY_RUN" != 1 ]]; then
  : "${VULTR_API_KEY:?VULTR_API_KEY is required}"
fi
if [[ ! "$REGION" =~ ^[a-z]{3,4}$ ]]; then
  fail_input "VULTR_PERF_REGION must be a Vultr region id."
fi

if [[ "$MODE" == soak ]]; then
  : "${GITHUB_SHA:?GITHUB_SHA is required}"
  if [[ ! "$GITHUB_SHA" =~ ^[0-9a-f]{40}$ ]]; then
    fail_input "GITHUB_SHA must be a full lowercase commit SHA."
  fi
  SERVER_REF="${SERVER_REF:-$GITHUB_SHA}"
  if [[ ! "$SERVER_REF" =~ ^[0-9a-f]{40}$ ]]; then
    fail_input "DW_SOAK_SERVER_REF must be a full lowercase commit SHA."
  fi
  if [[ -n "$SERVER_IMAGE" && ! "$SERVER_IMAGE" =~ ^[A-Za-z0-9._/-]+(:[A-Za-z0-9._-]+)?@sha256:[0-9a-f]{64}$ ]]; then
    fail_input "DW_SOAK_SERVER_IMAGE must be a digest-pinned image reference (or empty to build from source)."
  fi
  if ! hourly_price "$VM_PLAN" >/dev/null; then
    fail_input "Refusing unexpected VM plan: $VM_PLAN (vhp-2c-4gb-amd or vhp-4c-8gb-amd)."
  fi
  if [[ ! "$BACKENDS" =~ ^(pgsql|mysql|sqlite)(,(pgsql|mysql|sqlite)){0,2}$ ]]; then
    fail_input "DW_SOAK_BACKENDS must be a comma-separated subset of pgsql,mysql,sqlite."
  fi
  if [[ "$(tr ',' '\n' <<<"$BACKENDS" | sort | uniq -d)" != "" ]]; then
    fail_input "Refusing duplicate entries in DW_SOAK_BACKENDS='$BACKENDS'."
  fi
  if [[ ! "$DURATION_SECONDS" =~ ^[0-9]+$ ]] || ((DURATION_SECONDS < 15 || DURATION_SECONDS > 1800)); then
    fail_input "DW_SOAK_DURATION_SECONDS must be between 15 and 1800."
  fi
  if [[ ! "$DRAIN_SECONDS" =~ ^[0-9]+$ ]] || ((DRAIN_SECONDS < 15 || DRAIN_SECONDS > 600)); then
    fail_input "DW_SOAK_DRAIN_SECONDS must be between 15 and 600."
  fi
  if [[ ! "$CONCURRENCY" =~ ^[0-9]+$ ]] || ((CONCURRENCY < 1 || CONCURRENCY > 16)); then
    fail_input "DW_SOAK_CONCURRENCY must be between 1 and 16."
  fi
  if [[ ! "$RESTART_INTERVAL" =~ ^[0-9]+$ ]] || ((RESTART_INTERVAL < 10 || RESTART_INTERVAL > 600)); then
    fail_input "DW_SOAK_RESTART_INTERVAL must be between 10 and 600."
  fi
  if [[ ! "$MAX_MEMORY_MB" =~ ^[0-9]+$ ]] || ((MAX_MEMORY_MB < 64 || MAX_MEMORY_MB > 2048)); then
    fail_input "DW_SOAK_MAX_MEMORY_MB must be between 64 and 2048."
  fi
  if [[ ! "$MAX_VM_MINUTES" =~ ^[0-9]+$ ]] || ((MAX_VM_MINUTES < 30 || MAX_VM_MINUTES > 180)); then
    fail_input "DW_SOAK_MAX_VM_MINUTES must be between 30 and 180."
  fi
  if [[ ! "$MAX_SPEND_USD" =~ ^[0-9]+(\.[0-9]{1,2})?$ ]]; then
    fail_input "DW_SOAK_MAX_SPEND_USD must be a dollar amount such as 0.25."
  fi
  if [[ ! "$JOB_TIMEOUT_MINUTES" =~ ^[0-9]+$ ]] || ((JOB_TIMEOUT_MINUTES < MAX_VM_MINUTES + JOB_MARGIN_MINUTES + 5)); then
    fail_input "DW_SOAK_JOB_TIMEOUT_MINUTES must be at least DW_SOAK_MAX_VM_MINUTES plus $((JOB_MARGIN_MINUTES + 5))."
  fi

  backend_count=$(tr ',' '\n' <<<"$BACKENDS" | wc -l)
  build_minutes=25
  if [[ -n "$SERVER_IMAGE" ]]; then
    build_minutes=3
  fi
  per_backend_minutes=$(((DURATION_SECONDS + DRAIN_SECONDS + 179) / 60))
  EXPECTED_MINUTES=$((8 + build_minutes + backend_count * per_backend_minutes))
  if ((EXPECTED_MINUTES + COPY_MINUTES + TEARDOWN_MINUTES > MAX_VM_MINUTES)); then
    fail_input "Expected ${EXPECTED_MINUTES} minutes plus $((COPY_MINUTES + TEARDOWN_MINUTES)) for copy/teardown exceeds DW_SOAK_MAX_VM_MINUTES=${MAX_VM_MINUTES}."
  fi
  vm_price="$(hourly_price "$VM_PLAN")"
  billed_hours=$(((MAX_VM_MINUTES + 59) / 60))
  WORST_CASE_USD=$(awk -v p="$vm_price" -v h="$billed_hours" 'BEGIN { printf "%.3f", p * h }')
  cat <<EOF
Cost plan for $RUN_LABEL:
  VM $VM_PLAN \$$vm_price/h in $REGION
  expected: $EXPECTED_MINUTES min (backends=${BACKENDS}; ${DURATION_SECONDS}s soak + ${DRAIN_SECONDS}s drain each)
  worst case: VM lifetime cap $MAX_VM_MINUTES min -> $billed_hours billed h -> \$$WORST_CASE_USD (limit \$$MAX_SPEND_USD)
EOF
  if awk -v w="$WORST_CASE_USD" -v m="$MAX_SPEND_USD" 'BEGIN { exit !(w > m) }'; then
    fail_input "Refusing to start: worst-case cost \$$WORST_CASE_USD exceeds DW_SOAK_MAX_SPEND_USD=\$$MAX_SPEND_USD."
  fi
fi

WORK_DIR="$(mktemp -d)"
KEY_FILE="$WORK_DIR/id_ed25519"
KNOWN_HOSTS="$WORK_DIR/known_hosts"
PROVISION_LOG="$ARTIFACT_DIR/provisioning.log"
mkdir -p "$ARTIFACT_DIR"
if [[ "$MODE" == soak ]]; then
  : > "$PROVISION_LOG"
fi
INSTANCE_ID=""
INSTANCE_LABEL=""

log() {
  printf '%s %s\n' "$(date -u +'%Y-%m-%dT%H:%M:%SZ')" "$*" | tee -a "$PROVISION_LOG" >&2
}

summary_note() {
  if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    printf '%s\n' "$@" >> "$GITHUB_STEP_SUMMARY"
  fi
}

redact_api_error() {
  local text
  text="$(head -c 2000 "$1" | tr '\r\n' '  ')"
  if [[ -n "${VULTR_API_KEY:-}" ]]; then
    text="${text//"$VULTR_API_KEY"/<redacted>}"
  fi
  printf '%s' "${text:0:500}"
}

api_curl() {
  local method="$1" path="$2"
  shift 2
  curl --fail-with-body --silent --show-error \
    --connect-timeout 15 --max-time 60 \
    --request "$method" \
    --header "Authorization: Bearer $VULTR_API_KEY" \
    --header "Content-Type: application/json" \
    "$@" "$API_BASE$path"
}

dry_run_answer() {
  local method="$1" path="$2" write_out=0 arg
  shift 2
  for arg in "$@"; do
    [[ "$arg" == "%{http_code}" ]] && write_out=1
  done
  case "$method $path" in
    "POST /instances") echo '{"instance":{"id":"dry-run-soak-vm"}}' ;;
    "GET /instances?"*) echo '{"instances":[],"meta":{"links":{"next":""}}}' ;;
    "GET /instances/"*)
      if ((write_out)); then echo 404
      else echo '{"instance":{"status":"active","server_status":"ok","main_ip":"192.0.2.10"}}'
      fi ;;
    "DELETE "*) if ((write_out)); then echo 204; fi ;;
    *) echo '{}' ;;
  esac
}

api() {
  local method="$1" path="$2"
  shift 2
  if [[ "$DRY_RUN" == 1 ]]; then
    local body="" arg
    for arg in "$@"; do
      if [[ "$arg" == @* && -f "${arg#@}" ]]; then
        body=" $(jq -c 'if .user_data then .user_data = "<cloud-init, base64>" else . end' "${arg#@}")"
      fi
    done
    printf 'DRY-RUN Vultr API: %s %s%s\n' "$method" "$path" "$body" >&2
    dry_run_answer "$method" "$path" "$@"
    return 0
  fi
  local arg
  for arg in "$@"; do
    if [[ "$arg" == --output || "$arg" == --write-out ]]; then
      api_curl "$method" "$path" "$@"
      return
    fi
  done
  local body status rc=0
  body="$(mktemp)"
  status="$(api_curl "$method" "$path" "$@" --no-fail-with-body --output "$body" --write-out '%{http_code}')" || rc=$?
  if ((rc != 0)); then
    rm -f "$body"
    return "$rc"
  fi
  cat "$body"
  if [[ "$status" =~ ^2 ]]; then
    rm -f "$body"
    return 0
  fi
  log "ERROR: Vultr API $method ${path%%\?*} answered HTTP $status: $(redact_api_error "$body")"
  rm -f "$body"
  return 22
}

http_status() {
  local method="$1" path="$2"
  api "$method" "$path" --no-fail-with-body --max-time 15 --output /dev/null --write-out '%{http_code}' || echo 000
}

list_soak_instances() {
  local prefix="$1" cursor="" page
  while :; do
    page="$(api GET "/instances?per_page=500${cursor:+&cursor=$cursor}")" || return 1
    jq -e '.instances | type == "array"' <<<"$page" >/dev/null || return 1
    jq -r --arg p "$prefix" '.instances[]? | select(.label | startswith($p)) | "\(.id)\t\(.label)\t\(.date_created)"' <<<"$page" || return 1
    cursor="$(jq -r '.meta.links.next // ""' <<<"$page")" || return 1
    [[ -n "$cursor" ]] || break
  done
}

delete_verified() {
  local id="$1" label="${2:-}" attempt delete_status lookup_status listed
  for attempt in 1 2 3 4 5 6; do
    delete_status="$(http_status DELETE "/instances/$id")"
    lookup_status="$(http_status GET "/instances/$id")"
    listed=0
    if [[ -n "$label" && "$lookup_status" == 404 ]]; then
      listed="$(api GET "/instances?label=$label" --max-time 15 | jq -e '.instances | length')" || listed=unknown
    fi
    if [[ "$lookup_status" == 404 && "$listed" == 0 ]]; then
      log "Verified Vultr instance $id ${label:+($label) }is absent"
      return 0
    fi
    log "Cleanup attempt $attempt for instance $id: delete=$delete_status lookup=$lookup_status listed=$listed"
    if [[ "$delete_status" == 401 || "$delete_status" == 403 || "$lookup_status" == 401 || "$lookup_status" == 403 ]]; then
      break
    fi
    [[ "$attempt" -lt 6 ]] && sleep 10
  done
  log "ERROR: Unable to verify deletion of Vultr instance $id ${label:+($label)}"
  summary_note "## Cleanup required" "" "Vultr instance \`$id\` ${label:+(label \`$label\`) }was not confirmed absent. Run the Chaos Soak workflow with \`cleanup_only\`." ""
  return 1
}

# shellcheck disable=SC2329
cleanup() {
  local status=$?
  trap - EXIT INT TERM
  if [[ -n "$INSTANCE_ID" ]]; then
    if ! delete_verified "$INSTANCE_ID" "$INSTANCE_LABEL" && [[ "$status" -eq 0 ]]; then
      status=1
    fi
  fi
  rm -rf "$WORK_DIR"
  exit "$status"
}

sweep() {
  local only="${1:-}" now id label created age status=0 instances
  now="$(date -u +%s)"
  if ! instances="$(list_soak_instances "${only:-$LABEL_PREFIX-}")"; then
    log "ERROR: Could not list Vultr instances, so leftovers cannot be checked"
    return 1
  fi
  while IFS=$'\t' read -r id label created; do
    [[ -n "$id" ]] || continue
    age=$(((now - $(date -u -d "$created" +%s)) / 60))
    if [[ -z "$only" && "$age" -lt "$MAX_VM_MINUTES" ]]; then
      log "Keeping $label ($id): $age minutes old, within cap"
      continue
    fi
    log "Deleting leftover soak VM $label ($id), $age minutes old"
    delete_verified "$id" "$label" || status=1
  done <<<"$instances"
  return "$status"
}

if [[ "$MODE" == cleanup ]]; then
  trap 'rm -rf "$WORK_DIR"' EXIT
  if [[ -n "${DW_SOAK_CLEANUP_RUN:-}" ]]; then
    [[ "$DW_SOAK_CLEANUP_RUN" =~ ^[0-9]+-[0-9]+$ ]] || fail_input "DW_SOAK_CLEANUP_RUN must be <run id>-<attempt>."
    sweep "$LABEL_PREFIX-$DW_SOAK_CLEANUP_RUN-"
  else
    sweep
  fi
  exit $?
fi

trap cleanup EXIT INT TERM
if ! sweep; then
  log "ERROR: Leftovers from an earlier soak run could not be checked; refusing to create a new VM"
  exit 1
fi

if [[ "$DRY_RUN" == 1 ]]; then
  controller_ip="192.0.2.1"
else
  controller_ip="$(curl --fail --silent --show-error https://api.ipify.org)"
  if [[ ! "$controller_ip" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}$ ]]; then
    echo "Unable to determine the runner public IPv4 address." >&2
    exit 2
  fi
fi
ssh-keygen -q -t ed25519 -N '' -f "$KEY_FILE"
public_key="$(cat "$KEY_FILE.pub")"

cloud_init="$WORK_DIR/cloud-init.yml"
cat > "$cloud_init" <<EOF
#cloud-config
package_update: true
package_upgrade: false
ssh_pwauth: false
disable_root: true
users:
  - default
  - name: $SSH_USER
    gecos: Durable Workflow soak runner
    groups: [adm, sudo]
    shell: /bin/bash
    sudo: ALL=(ALL) NOPASSWD:ALL
    ssh_authorized_keys:
      - $public_key
packages:
  - ca-certificates
  - curl
  - docker.io
  - docker-buildx
  - git
  - jq
  - python3
  - ufw
write_files:
  - path: /etc/ssh/sshd_config.d/90-durable-workflow-soak.conf
    permissions: '0644'
    content: |
      PasswordAuthentication no
      KbdInteractiveAuthentication no
      PermitRootLogin no
runcmd:
  - systemctl enable --now docker
  - usermod -aG docker $SSH_USER
  - ufw default deny incoming
  - ufw default allow outgoing
  - ufw allow from $controller_ip to any port 22 proto tcp
  - ufw --force enable
  - systemctl reload ssh
EOF

CREATE_AT="$(date -u +%s)"
VM_END=$((CREATE_AT + MAX_VM_MINUTES * 60))
JOB_LIMIT=$((SCRIPT_START + (JOB_TIMEOUT_MINUTES - JOB_MARGIN_MINUTES) * 60))
((VM_END > JOB_LIMIT)) && VM_END=$JOB_LIMIT
WORK_END=$((VM_END - TEARDOWN_MINUTES * 60))
SOAK_END=$((WORK_END - COPY_MINUTES * 60))

INSTANCE_LABEL="$RUN_LABEL-vm"
payload="$WORK_DIR/vm.json"
jq -n \
  --arg region "$REGION" --arg plan "$VM_PLAN" --arg label "$INSTANCE_LABEL" \
  --arg tag "$LABEL_PREFIX" --arg run "$RUN_LABEL" \
  --arg user_data "$(base64 -w 0 "$cloud_init")" --argjson os_id "$OS_ID" \
  '{region: $region, plan: $plan, os_id: $os_id, label: $label, hostname: $label,
    tags: [$tag, $run], user_data: $user_data, enable_ipv6: false, activation_email: false}' > "$payload"

log "Creating soak VM: region=$REGION plan=$VM_PLAN os_id=$OS_ID label=$INSTANCE_LABEL"
trap '' INT TERM
INSTANCE_ID="$(api POST /instances --data-binary "@$payload" | jq -er '.instance.id')"
trap cleanup EXIT INT TERM
log "Created soak VM $INSTANCE_ID"

before() { (($(date -u +%s) < $1)); }
wait_active() {
  local details status server_status ip
  for _ in $(seq 1 90); do
    before "$WORK_END" || break
    details="$(api GET "/instances/$INSTANCE_ID")"
    status="$(jq -r '.instance.status // ""' <<<"$details")"
    server_status="$(jq -r '.instance.server_status // ""' <<<"$details")"
    ip="$(jq -r '.instance.main_ip // ""' <<<"$details")"
    if [[ "$status" == active && "$server_status" == ok && -n "$ip" && "$ip" != 0.0.0.0 ]]; then
      echo "$ip"
      return 0
    fi
    sleep 10
  done
  echo "Vultr instance $INSTANCE_ID did not become active." >&2
  return 1
}

VM_IP="$(wait_active)"
log "Soak VM $INSTANCE_ID active at $VM_IP"

if [[ "$DRY_RUN" == 1 ]]; then
  cat >&2 <<EOF
DRY-RUN remote steps (no SSH in a dry run):
  wait for SSH and cloud-init on $VM_IP
  checkout harness $GITHUB_SHA (Server $SERVER_REF, image=${SERVER_IMAGE:-build-from-source})
  python3 scripts/perf/vultr_soak_remote.py --backends $BACKENDS --duration-seconds $DURATION_SECONDS --drain-seconds $DRAIN_SECONDS --concurrency $CONCURRENCY --restart-interval $RESTART_INTERVAL --max-server-memory-mb $MAX_MEMORY_MB --plan $VM_PLAN --region $REGION --server-ref $SERVER_REF
  copy build/soak-chaos to $ARTIFACT_DIR
EOF
  exit 0
fi

ssh_options=(
  -i "$KEY_FILE"
  -o BatchMode=yes
  -o ConnectTimeout=10
  -o ServerAliveInterval=30
  -o ServerAliveCountMax=6
  -o StrictHostKeyChecking=accept-new
  -o "UserKnownHostsFile=$KNOWN_HOSTS"
)
time_left() {
  local left=$(($1 - $(date -u +%s)))
  ((left > 0)) || return 1
  echo "$left"
}
remote_until() {
  local end="$1" left
  shift
  left="$(time_left "$end")" || return 124
  # shellcheck disable=SC2029
  timeout --kill-after=10 "$left" ssh "${ssh_options[@]}" "$SSH_USER@$VM_IP" "$@"
}

log "Waiting for SSH and cloud-init on $VM_IP"
ready=false
for _ in $(seq 1 90); do
  before "$WORK_END" || break
  if remote_until "$WORK_END" true >/dev/null 2>&1; then ready=true; break; fi
  sleep 10
done
[[ "$ready" == true ]] || { echo "VM $VM_IP did not become reachable over SSH." >&2; exit 1; }
remote_until "$WORK_END" 'sudo cloud-init status --wait >/dev/null; docker version >/dev/null'

log "Checking out Server commit $SERVER_REF on $VM_IP"
remote_until "$WORK_END" "bash -s -- '$GITHUB_SHA' '$SERVER_REF'" <<'REMOTE'
set -euo pipefail
mkdir -p "$HOME/server" && cd "$HOME/server"
git init --quiet
git remote add origin https://github.com/durable-workflow/server.git
git fetch --quiet --depth=1 origin "$2"
git checkout --quiet --detach FETCH_HEAD
test "$(git rev-parse HEAD)" = "$2"
if [[ "$1" != "$2" ]]; then
  git fetch --quiet --depth=1 origin "$1"
  git checkout "$1" -- scripts/perf/soak_chaos.py scripts/perf/vultr_soak_remote.py scripts/perf/perf_common.py benchmarks/temporal-compare/images.lock.json
fi
REMOTE

remaining=$((SOAK_END - $(date -u +%s) - 30))
if ((remaining < 180)); then
  echo "Less than three minutes remain before soak deadline; aborting." >&2
  exit 1
fi

log "Running multi-replica chaos soak on $VM_IP (at most ${remaining}s)"
set +e
remote_until "$SOAK_END" "bash -s -- '$remaining' '$BACKENDS' '$DURATION_SECONDS' '$DRAIN_SECONDS' '$CONCURRENCY' '$RESTART_INTERVAL' '$MAX_MEMORY_MB' '$VM_PLAN' '$REGION' '$SERVER_REF' '$SERVER_IMAGE'" <<'REMOTE'
set -euo pipefail
cd "$HOME/server"
img_args=()
if [[ -n "${11}" ]]; then
  img_args=(--server-image "${11}")
else
  img_args=(--build-source)
fi
timeout --signal=TERM --kill-after=60 "$1" python3 scripts/perf/vultr_soak_remote.py \
  --backends "$2" \
  --duration-seconds "$3" \
  --drain-seconds "$4" \
  --concurrency "$5" \
  --restart-interval "$6" \
  --max-server-memory-mb "$7" \
  --plan "$8" \
  --region "$9" \
  --server-ref "${10}" \
  "${img_args[@]}"
REMOTE
soak_status=$?
set -e

# shellcheck disable=SC2016
if ! remote_until "$WORK_END" 'tar -C "$HOME/server/build/soak-chaos" -czf - .' | tar -C "$ARTIFACT_DIR" -xzf -; then
  log "WARNING: soak artifacts could not be copied from $VM_IP"
  [[ "$soak_status" -eq 0 ]] && soak_status=1
fi
log "Soak finished with status $soak_status"
exit "$soak_status"
