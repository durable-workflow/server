#!/usr/bin/env bash
# Build the exact debug executable or PostgreSQL test suite for this run.
set -euo pipefail
[[ $# -eq 1 ]] || exit 2
root=$(/usr/bin/git rev-parse --show-toplevel)
cd "$root"
image=${NATIVE_RUST_IMAGE:?NATIVE_RUST_IMAGE must be the pinned workflow compiler}
node scripts/ci/native-debug-artifact.mjs identity >/dev/null
: "${RESOURCE_SCOPE:?RESOURCE_SCOPE must be unique to this workflow job}"
[[ "$RESOURCE_SCOPE" == "dw-native-debug-${GITHUB_RUN_ID:?}-${GITHUB_RUN_ATTEMPT:?}-${GITHUB_JOB:?}" ]]
output=$(realpath -m "$1")
case "$output" in "$root"/*) ;; *) echo 'native debug output must be inside this checkout' >&2; exit 2 ;; esac
[[ ! -e "$output" ]]
mkdir -p "$output" cargo-home rust-target
# The library's codegen alone peaks near 6.4 GB with debug info (6.38 GB on
# main before server#1746 slice 4, 6.53 GB after), past a 6 GiB cap.
memory=8g
jobs=2
command='set -e; rustc --version; cargo check --locked --offline --all-targets; cargo build --locked --offline --bin durable-workflow-server'
if [[ ${NATIVE_DEBUG_ARTIFACT_KIND:-server} == postgres-tests ]]; then
  memory=8g
  jobs=1
  command='set -e; rustc --version; cargo test --locked --offline --lib --test execution --no-run --message-format=json-render-diagnostics > /artifact/cargo-messages.jsonl'
fi
started=$SECONDS
docker run --rm --init --name "$RESOURCE_SCOPE-clean" \
  --label "dw.task=server-native-debug-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}" \
  --user="$(id -u):$(id -g)" --network=none --cpus=2 --memory=2g --memory-swap=2g \
  -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target \
  -v "$root:/source:ro" -v "$root/cargo-home:/cargo" -v "$root/rust-target:/target" -w /source \
  "$image" cargo clean --locked --offline --package durable-workflow-server
if ! docker run --rm --init --name "$RESOURCE_SCOPE-build" \
  --label "dw.task=server-native-debug-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}" \
  --user="$(id -u):$(id -g)" --network=none --cpus=2 --memory="$memory" --memory-swap="$memory" \
  -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target -e CARGO_BUILD_JOBS="$jobs" \
  -v "$root:/source:ro" -v "$root/cargo-home:/cargo" -v "$root/rust-target:/target" \
  -v "$output:/artifact" -w /source "$image" bash -c "$command" \
  > "$output.build.txt" 2>&1; then
  tail -n 40 "$output.build.txt" >&2
  exit 1
fi
if [[ ${NATIVE_DEBUG_ARTIFACT_KIND:-server} == postgres-tests ]]; then
  node scripts/ci/native-debug-artifact.mjs stage-postgres-tests "$output" "$output/cargo-messages.jsonl" rust-target
  unlink "$output/cargo-messages.jsonl"
else
  cp rust-target/debug/durable-workflow-server "$output/server"
fi
cat "$output.build.txt"
compiler=$(sed -n '/^rustc [0-9]/{p;q;}' "$output.build.txt")
node scripts/ci/native-debug-artifact.mjs create "$output" "$compiler" "$((SECONDS-started))"
