#!/usr/bin/env bash
# Build release Servers with and without the Waterline UI in ui/dist
# (server#1691) with the compiler Dockerfile.native uses, copy them to
# <output>/server and <output>/server-without-ui, and report the size cost.
# Also require Dockerfile.native's ui stage to use the Node in ui/.node-version.
# Usage: waterline-ui-embed.sh <output directory>
set -euo pipefail
[[ $# -eq 1 ]] || { echo "usage: $0 <output directory>" >&2; exit 2; }
root=$(/usr/bin/git rev-parse --show-toplevel)
cd "$root"
: "${RESOURCE_SCOPE:?RESOURCE_SCOPE must be unique to this workflow job}"
[[ "$RESOURCE_SCOPE" == "dw-waterline-${GITHUB_RUN_ID:?}-${GITHUB_RUN_ATTEMPT:?}-${GITHUB_JOB:?}" ]]
output=$(realpath -m "$1")
case "$output" in "$root"/*) ;; *) echo 'output must be inside this checkout' >&2; exit 2 ;; esac
[[ -f ui/dist/index.html ]] || { echo 'ui/dist has no built UI' >&2; exit 1; }

node_version=$(cat ui/.node-version)
if ! grep -Eq "^FROM mirror\.gcr\.io/library/node:${node_version//./\\.}-bookworm-slim@sha256:[0-9a-f]{64} AS ui$" Dockerfile.native; then
  echo "Dockerfile.native's ui stage must use node:${node_version}, as ui/.node-version says" >&2
  exit 1
fi
# The compiler of Dockerfile.native's build stage.
image=$(sed -n 's/^FROM \(mirror\.gcr\.io\/library\/rust@sha256:[0-9a-f]\{64\}\) AS build$/\1/p' Dockerfile.native)
[[ -n "$image" ]]

mkdir -p "$output" cargo-home rust-target
build() {
  docker run --rm --init --name "$RESOURCE_SCOPE-build" \
    --label "dw.task=server-waterline-embed-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}" \
    --user="$(id -u):$(id -g)" --cpus=4 --memory=12g --memory-swap=12g \
    -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_RELEASE_DEBUG=0 \
    -e "DW_WATERLINE_UI_DIST=$1" \
    -v "$root:/source:ro" -v "$root/cargo-home:/cargo" -v "$root/rust-target:/target" -w /source \
    "$image" cargo build --release --locked --bin durable-workflow-server
}
build ""
cp rust-target/release/durable-workflow-server "$output/server-without-ui"
build ui/dist
cp rust-target/release/durable-workflow-server "$output/server"

without=$(stat -c %s "$output/server-without-ui")
with=$(stat -c %s "$output/server")
dist=$(du -sb ui/dist | cut -f1)
summary=${GITHUB_STEP_SUMMARY:-/dev/stdout}
{
  echo '### Waterline UI binary-size cost (linux/amd64 release)'
  echo
  echo '| Build | Bytes |'
  echo '| --- | ---: |'
  echo "| Without the UI | $without |"
  echo "| With the UI | $with |"
  echo "| Difference | $((with - without)) |"
  echo "| ui/dist | $dist |"
} >> "$summary"
echo "Release binary: $without bytes without the UI, $with with it (+$((with - without)))."
