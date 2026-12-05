#!/usr/bin/env bash
# Round-trip a Native MySQL schema through a logical backup (Server #1514).
#
# usage: mysql-logical-backup.sh fresh|repair OUTPUT_DIR
#
#   fresh   SERVER_BIN bootstraps an empty database.
#   repair  PREIMAGE_IMAGE, a published release whose bootstrap stored
#           checkpoint trigger bodies with a trailing semicolon, bootstraps
#           the database. SERVER_BIN either opens it with a warning or
#           requires a schema upgrade. When the version changes, first prove
#           that the documented pre-upgrade dump restores under PREIMAGE_IMAGE.
#           SERVER_BIN then runs schema-upgrade and repairs the triggers.
#
# Native is then stopped and the database dumped with mysqldump using the
# client flags from the issue plus --routines. The dump is restored into an
# empty database on a second server of the same MySQL image, using the
# documented import flags. SERVER_BIN must then pass schema-check (the
# read-only catalog, trigger, function, view and definer check) and open the
# restored database. Every checkpoint trigger must then fire exactly once. In
# repair mode, PREIMAGE_IMAGE checks the restored backup that still carries
# its schema version. It must refuse the upgraded backup if the version changed.
#
# Required environment: RESOURCE_SCOPE, the prefix of this job's container and
# network names, built from GITHUB_RUN_ID, GITHUB_RUN_ATTEMPT, GITHUB_JOB and
# the mode, MYSQL_IMAGE (pinned by
# digest), SERVER_BIN (a native server executable), NATIVE_RUST_IMAGE (the
# image SERVER_BIN runs in) and, for repair, PREIMAGE_IMAGE (pinned by
# digest). DW_BACKUP_SCOPE_PREFIX replaces the name prefix for local runs.
# The caller removes the containers and network afterwards, even after a
# failure: RESOURCE_SCOPE-{native,source,target} and RESOURCE_SCOPE-net.
set -euo pipefail
[[ $# -eq 2 ]] || { echo "usage: $0 fresh|repair OUTPUT_DIR" >&2; exit 2; }
mode=$1
out=$2
case "$mode" in fresh|repair) ;; *) echo "unknown mode: $mode" >&2; exit 2 ;; esac
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
: "${RESOURCE_SCOPE:?RESOURCE_SCOPE must be unique to this job}"
# Container names are database host names: keep the longest one a valid
# DNS label (63 characters).
(( ${#RESOURCE_SCOPE} + 7 <= 63 )) || { echo "RESOURCE_SCOPE is too long for a host name" >&2; exit 2; }
[[ "$RESOURCE_SCOPE" == "${DW_BACKUP_SCOPE_PREFIX:-dw-backup}-${GITHUB_RUN_ID:?}-${GITHUB_RUN_ATTEMPT:?}-${GITHUB_JOB:?}-$mode" ]]
mysql_image=${MYSQL_IMAGE:?MYSQL_IMAGE must name a MySQL image by digest}
runner_image=${NATIVE_RUST_IMAGE:?NATIVE_RUST_IMAGE must name the image SERVER_BIN runs in}
server=$(realpath "${SERVER_BIN:?SERVER_BIN must name a native server executable}")
[[ -x "$server" ]]
preimage=
if [[ "$mode" == repair ]]; then
  preimage=${PREIMAGE_IMAGE:?PREIMAGE_IMAGE must name a published Native image by digest}
fi
mkdir -p "$out"
out=$(realpath "$out")

database=dw_native
# Throwaway credentials for these disposable servers, new on every run.
root_password=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
app_password=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
# The client flags from Server #1514, plus --routines: without it a dump
# omits the checkpoint catalog function and the view that reads it cannot
# be restored.
dump_flags=(--single-transaction --quick --hex-blob --column-statistics=0 --set-gtid-purged=OFF --no-tablespaces --routines)
import_flags=(--batch --skip-column-names --binary-mode)

docker network create "$RESOURCE_SCOPE-net" >/dev/null

# The application account receives ALL on the database, which includes
# TRIGGER, CREATE ROUTINE and LOCK TABLES. The binary log is on, as it is by
# default, and trusts this account to create stored code.
docker run -d --init --name "$RESOURCE_SCOPE-source" --network "$RESOURCE_SCOPE-net" \
  --cpus=1 --memory=1g --memory-swap=1g \
  -e MYSQL_ROOT_PASSWORD="$root_password" -e MYSQL_DATABASE="$database" \
  -e MYSQL_USER=dw_app -e MYSQL_PASSWORD="$app_password" \
  "$mysql_image" --log-bin-trust-function-creators=ON >/dev/null
docker run -d --init --name "$RESOURCE_SCOPE-target" --network "$RESOURCE_SCOPE-net" \
  --cpus=1 --memory=1g --memory-swap=1g \
  -e MYSQL_ROOT_PASSWORD="$root_password" -e MYSQL_DATABASE="$database" \
  -e MYSQL_USER=dw_app -e MYSQL_PASSWORD="$app_password" \
  "$mysql_image" --log-bin-trust-function-creators=ON >/dev/null

sql() {
  # sql CONTAINER [mysql arguments...]: run the mysql client as root.
  local container=$1
  shift
  docker exec -i -e MYSQL_PWD="$root_password" "$container" mysql -uroot -h127.0.0.1 "$@"
}

for name in "$RESOURCE_SCOPE-source" "$RESOURCE_SCOPE-target"; do
  # The entrypoint's initialization server listens on the socket only, so a
  # TCP answer comes from the final server.
  ready=
  for _ in $(seq 1 90); do
    # Ready once the application account itself can sign in over TCP.
    if docker exec -e MYSQL_PWD="$app_password" "$name" \
      mysql -udw_app -h127.0.0.1 -N -e 'SELECT 1' "$database" >/dev/null 2>&1; then
      ready=1
      break
    fi
    sleep 2
  done
  [[ -n "$ready" ]] || { docker logs "$name" 2>&1 | tail -n 40 >&2; echo "$name did not start" >&2; exit 1; }
done
sql "$RESOURCE_SCOPE-source" -N -e 'SELECT VERSION()' > "$out/mysql-version.txt"

native() {
  # native DB_HOST COMMAND: run SERVER_BIN once as the application account.
  local host=$1 command=$2
  docker run --rm --init --name "$RESOURCE_SCOPE-native" --network "$RESOURCE_SCOPE-net" \
    --cpus=1 --memory=1g --memory-swap=1g --user "$(id -u):$(id -g)" \
    -e DW_RUST_EXPERIMENTAL=1 -e DB_CONNECTION=mysql -e DB_HOST="$host" -e DB_PORT=3306 \
    -e DB_DATABASE="$database" -e DB_USERNAME=dw_app -e DB_PASSWORD="$app_password" \
    -v "$server:/usr/local/bin/dw-native-under-test:ro" \
    --entrypoint /usr/local/bin/dw-native-under-test "$runner_image" "$command"
}

preimage_run() {
  # preimage_run DB_HOST COMMAND: run the published image once.
  local host=$1 command=$2
  docker run --rm --init --name "$RESOURCE_SCOPE-native" --network "$RESOURCE_SCOPE-net" \
    --cpus=1 --memory=1g --memory-swap=1g \
    -e DW_RUST_EXPERIMENTAL=1 -e DB_CONNECTION=mysql -e DB_HOST="$host" -e DB_PORT=3306 \
    -e DB_DATABASE="$database" -e DB_USERNAME=dw_app -e DB_PASSWORD="$app_password" \
    "$preimage" "$command"
}

logged() {
  # logged FILE COMMAND...: append the command's output to FILE, once. A
  # failure prints the output and stops the run; nothing is retried.
  local file=$1
  shift
  if "$@" >> "$file" 2>&1; then return 0; fi
  cat "$file" >&2
  echo "failed: $*" >&2
  exit 1
}

terminated_triggers() {
  local container=$1
  sql "$container" -N -B "$database" -e "SELECT COUNT(*) FROM information_schema.TRIGGERS
    WHERE EVENT_OBJECT_SCHEMA=DATABASE() AND ACTION_STATEMENT REGEXP ';[[:space:]]*\$'"
}

stored_code() {
  # Every stored definition the dump must carry, in a stable order.
  local container=$1
  sql "$container" -N -B "$database" -e "
    SELECT 'trigger', TRIGGER_NAME, EVENT_OBJECT_TABLE, EVENT_MANIPULATION, ACTION_TIMING,
      ACTION_ORDER, DEFINER, SHA2(ACTION_STATEMENT, 256)
    FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA=DATABASE()
    UNION ALL
    SELECT 'routine', ROUTINE_NAME, ROUTINE_TYPE, SECURITY_TYPE, SQL_DATA_ACCESS, IS_DETERMINISTIC,
      DEFINER, SHA2(TRIM(TRAILING ';' FROM TRIM(ROUTINE_DEFINITION)), 256)
    FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA=DATABASE()
    UNION ALL
    SELECT 'view', TABLE_NAME, SECURITY_TYPE, CHECK_OPTION, IS_UPDATABLE, '', DEFINER, SHA2(VIEW_DEFINITION, 256)
    FROM information_schema.VIEWS WHERE TABLE_SCHEMA=DATABASE()
    ORDER BY 1, 2"
}

dump_source() {
  docker exec -e MYSQL_PWD="$root_password" "$RESOURCE_SCOPE-source" \
    mysqldump -uroot -h127.0.0.1 "${dump_flags[@]}" "$database"
}

version_changed=0
if [[ "$mode" == repair ]]; then
  logged "$out/preimage-bootstrap.txt" preimage_run "$RESOURCE_SCOPE-source" schema-bootstrap
  before=$(terminated_triggers "$RESOURCE_SCOPE-source")
  echo "$before" > "$out/preimage-terminated-triggers.txt"
  # The published preimage must actually have the shape being repaired.
  if (( before == 0 )); then
    echo "PREIMAGE_IMAGE stored no terminated trigger bodies; nothing to repair" >&2
    exit 1
  fi
  if native "$RESOURCE_SCOPE-source" schema-bootstrap > "$out/native-bootstrap.txt" 2>&1; then
    grep -q '"event":"native_checkpoint_triggers_need_repair"' "$out/native-bootstrap.txt"
  else
    grep -Fxq native_schema_upgrade_required "$out/native-bootstrap.txt" || { cat "$out/native-bootstrap.txt" >&2; exit 1; }
    version_changed=1
    # Restore the stopped preimage using the supported 3.35.1 procedure.
    # Keep the source unchanged for the candidate's direct upgrade below.
    dump_source | sed -E '/^\/\*!50003 CREATE\*\/ .*\*\/ \/\*!50003 TRIGGER `dw_child_summary_/s/;[[:space:]]*\*\/;;$/ *\/;;/' \
      > "$out/pre-upgrade-dump.sql"
    logged "$out/pre-upgrade-import.txt" sql "$RESOURCE_SCOPE-target" "${import_flags[@]}" "$database" < "$out/pre-upgrade-dump.sql"
    logged "$out/restored-preimage-schema-check.txt" preimage_run "$RESOURCE_SCOPE-target" schema-check
    sql "$RESOURCE_SCOPE-target" -e 'DROP DATABASE `dw_native`; CREATE DATABASE `dw_native`'
  fi
  # Startup must leave the original trigger bodies for the upgrade to replace.
  [[ $(terminated_triggers "$RESOURCE_SCOPE-source") == "$before" ]]
  logged "$out/native-schema-upgrade.txt" native "$RESOURCE_SCOPE-source" schema-upgrade
  grep -Eq "\"replaced_triggers\":${before}[,}]" "$out/native-schema-upgrade.txt"
  [[ $(terminated_triggers "$RESOURCE_SCOPE-source") == 0 ]]
else
  logged "$out/native-bootstrap.txt" native "$RESOURCE_SCOPE-source" schema-bootstrap
fi
terminated_triggers "$RESOURCE_SCOPE-source" > "$out/terminated-triggers-before-dump.txt"
stored_code "$RESOURCE_SCOPE-source" > "$out/source-stored-code.tsv"

# Native has exited; dump the stopped database.
dump_source > "$out/dump.sql"
grep -c 'TRIGGER `dw_child_summary_' "$out/dump.sql" > "$out/dumped-triggers.txt" || true

if ! sql "$RESOURCE_SCOPE-target" "${import_flags[@]}" "$database" < "$out/dump.sql" > "$out/import.txt" 2>&1; then
  cat "$out/import.txt" >&2
  echo "the logical backup did not restore into an empty database" >&2
  exit 1
fi
stored_code "$RESOURCE_SCOPE-target" > "$out/restored-stored-code.tsv"
if ! diff -u "$out/source-stored-code.tsv" "$out/restored-stored-code.tsv" > "$out/stored-code.diff"; then
  cat "$out/stored-code.diff" >&2
  echo "the restored trigger, function or view definitions differ from the source" >&2
  exit 1
fi
[[ $(grep -c '^trigger' "$out/restored-stored-code.tsv") -eq 27 ]]
[[ $(grep -c '^routine' "$out/restored-stored-code.tsv") -eq 1 ]]
[[ $(grep -c '^view' "$out/restored-stored-code.tsv") -eq 1 ]]

logged "$out/restored-schema-check.txt" native "$RESOURCE_SCOPE-target" schema-check
logged "$out/restored-open.txt" native "$RESOURCE_SCOPE-target" schema-bootstrap
if [[ "$mode" == repair ]]; then
  if (( version_changed )); then
    if preimage_run "$RESOURCE_SCOPE-target" schema-check > "$out/upgraded-preimage-refusal.txt" 2>&1; then
      echo "PREIMAGE_IMAGE unexpectedly accepted the upgraded restored schema" >&2
      exit 1
    fi
    grep -Fxq native_schema_newer_than_binary "$out/upgraded-preimage-refusal.txt"
  else
    logged "$out/restored-preimage-schema-check.txt" preimage_run "$RESOURCE_SCOPE-target" schema-check
  fi
fi

generation=$(sql "$RESOURCE_SCOPE-target" -N -B "$database" < "$root/scripts/ci/mysql-checkpoint-trigger-probe.sql" | tail -n 1)
echo "$generation" > "$out/trigger-probe-generation.txt"
if [[ "$generation" != 27 ]]; then
  echo "the restored checkpoint triggers advanced the probe generation to $generation, not 27" >&2
  exit 1
fi
# The probe left no rows or routines behind.
logged "$out/restored-schema-check.txt" native "$RESOURCE_SCOPE-target" schema-check
echo "mysql logical backup round trip ($mode) passed: $(cat "$out/mysql-version.txt"), 27 triggers restored and fired"
