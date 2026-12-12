#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 || ( "$1" != --result-dir && "$1" != --cleanup ) ]]; then
  printf '%s\n' 'Usage: worker-versioning-rust-host-published-artifacts.sh {--result-dir|--cleanup} DIR' >&2
  exit 2
fi
for variable in DW_SERVER_VERSION DW_RUST_SDK_VERSION; do
  [[ "${!variable:-}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
done
if [[ -n "${DW_RUST_SDK_PREVIOUS_VERSION:-}" ]]; then
  [[ "$DW_RUST_SDK_PREVIOUS_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
  [[ "$DW_RUST_SDK_PREVIOUS_VERSION" != "$DW_RUST_SDK_VERSION" ]]
fi
if [[ "${DW_WV_MIXED_COHORTS:-0}" == 1 ]]; then
  for variable in DW_PHP_SDK_VERSION DW_PYTHON_SDK_VERSION; do
    [[ "${!variable:-}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
  done
fi
[[ "${DW_SERVER_IMAGE:-}" =~ ^(docker.io/)?durableworkflow/server@sha256:[0-9a-f]{64}$ ]]
mkdir -p "$2"
result_dir="$(cd "$2" && pwd)"
mode="$1"
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
run_id="${DW_JOB_RESOURCE_PREFIX:-${GITHUB_RUN_ID:-$(date -u +%s)}-${GITHUB_RUN_ATTEMPT:-$$}-${GITHUB_JOB:-rust-versioning}}"
resource="dw-wv-rust-${run_id}"
rust_image="${DW_WV_RUST_IMAGE:-rust@sha256:300ec56abce8cc9448ddea2172747d048ed902a3090e6b57babb2bf19f754081}"

cleanup() {
  local status=$?
  if [[ "$mode" != --cleanup ]]; then
    docker logs "$resource-server" > "$result_dir/server.log" 2>&1 || true
  fi
  docker rm -f -v "$resource-mixed" "$resource-runner" "$resource-server" "$resource-node" >/dev/null 2>&1 || true
  docker image rm "$resource-mixed:qualification" >/dev/null 2>&1 || true
  docker volume rm "$resource-database" >/dev/null 2>&1 || true
  docker network rm "$resource" >/dev/null 2>&1 || true
  exit "$status"
}
if [[ "$mode" == --cleanup ]]; then cleanup; fi
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

docker pull "$DW_SERVER_IMAGE"
docker inspect "$DW_SERVER_IMAGE" > "$result_dir/server-image.json"
docker network create "$resource" >/dev/null
# The native Server on its default SQLite database, which it initializes on
# first start.
release_tag="$(docker inspect --format '{{ index .Config.Labels "dev.durable-workflow.release.tag" }}' "$DW_SERVER_IMAGE")"
if [[ "$release_tag" != "$DW_SERVER_VERSION" || "$release_tag" != 3.* ]]; then
  printf 'DW_SERVER_IMAGE is release %s, not the native release %s.\n' "${release_tag:-unlabelled}" "$DW_SERVER_VERSION" >&2
  exit 1
fi
printf '{"server":{"version":"%s","image":"%s"}}\n' "$release_tag" "$DW_SERVER_IMAGE" > "$result_dir/server-source-release.json"
docker volume create "$resource-database" >/dev/null
docker run -d --init --name "$resource-server" --network "$resource" --volume "$resource-database:/app/database" \
  -e DW_AUTH_DRIVER=token -e DW_AUTH_TOKEN=dev-token "$DW_SERVER_IMAGE" >/dev/null
# The image has no curl or python; bash reads /api/ready.
ready_probe='exec 3<>/dev/tcp/127.0.0.1/8080 && printf "GET /api/ready HTTP/1.0\r\nHost: localhost\r\n\r\n" >&3 && cat <&3'
for attempt in $(seq 1 60); do
  if response="$(docker exec "$resource-server" bash -c "$ready_probe" 2>/dev/null)" && [[ "$response" == "HTTP/1."?" 200"* ]]; then
    printf '%s\n' "${response#*$'\r\n\r\n'}" > "$result_dir/readiness.json"
    break
  fi
  if [[ "$attempt" == 60 ]]; then printf '%s\n' 'Native Server readiness deadline expired' >&2; exit 1; fi
  sleep 1
done

docker create --name "$resource-node" node:22-slim >/dev/null
docker cp "$resource-node:/usr/local/bin/node" "$result_dir/node"
docker run --rm --init --user "$(id -u):$(id -g)" \
  --name "$resource-runner" --network "$resource" --cpus=2 --memory=2g \
  --volume "$repo_root:/repo:ro" --volume "$result_dir:/result" \
  -e CARGO_HOME=/result/cargo -e CARGO_TARGET_DIR=/result/target -e CARGO_BUILD_JOBS=2 \
  -e DW_SERVER_VERSION -e DW_SERVER_IMAGE -e DW_RUST_SDK_VERSION -e DW_RUST_SDK_PREVIOUS_VERSION -e DW_WV_RUNNER_COMMIT \
  -e DW_WV_NAMESPACE="${DW_WV_NAMESPACE:-rust-worker-versioning}" \
  -e DW_WV_SERVER_URL="http://$resource-server:8080" \
  -e DW_WV_RESULT_DIR=/result -e DW_WV_RUN_ROOT=/result/run \
  "$rust_image" /result/node /repo/scripts/conformance/worker-versioning-rust-published-workers.mjs

if [[ "${DW_WV_MIXED_COHORTS:-0}" == 1 ]]; then
  context="$result_dir/mixed-build"
  mkdir -p "$context"
  cp "$result_dir/target/debug/worker-versioning-rust-probe" "$context/"
  cp "$result_dir/run/published-rust-worker-shard/Cargo.toml" "$result_dir/worker-versioning-rust-Cargo.toml"
  rm -r "$result_dir/target" "$result_dir/cargo" "$result_dir/run"
  cp "$repo_root"/scripts/conformance/worker-versioning-mixed-* "$context/"
  cp "$repo_root/scripts/conformance/worker-versioning-mixed.Dockerfile" "$context/Dockerfile"
  cp "$repo_root/scripts/ci/bootstrap-patched-pip.sh" "$repo_root/scripts/ci/blocked_roots.py" "$context/"
  docker build --tag "$resource-mixed:qualification" \
    --build-arg PHP_SDK_VERSION="$DW_PHP_SDK_VERSION" \
    --build-arg PYTHON_SDK_VERSION="$DW_PYTHON_SDK_VERSION" "$context" \
    > "$result_dir/mixed-image-build.log" 2>&1
  docker inspect "$resource-mixed:qualification" > "$result_dir/mixed-consumer-image.json"
  docker run --rm --init --user "$(id -u):$(id -g)" \
    --name "$resource-mixed" --network "$resource" --cpus=2 --memory=2g \
    --volume "$result_dir:/result" \
    -e DW_SERVER_VERSION -e DW_SERVER_IMAGE -e DW_RUST_SDK_VERSION \
    -e DW_PHP_SDK_VERSION -e DW_PYTHON_SDK_VERSION -e DW_WV_RUNNER_COMMIT \
    -e DW_WV_NAMESPACE="${DW_WV_NAMESPACE:-rust-worker-versioning}" \
    -e DW_WV_SERVER_URL="http://$resource-server:8080" -e DW_WV_RESULT_DIR=/result \
    "$resource-mixed:qualification" > "$result_dir/mixed-execution.log" 2>&1
fi
