#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
base_sha="${1:-}"
RESOURCE_SCOPE="${RESOURCE_SCOPE:-server-openapi-${GITHUB_RUN_ID:-local}-${GITHUB_RUN_ATTEMPT:-1}-${GITHUB_JOB:-$$}}"
if [[ ! "$base_sha" =~ ^[0-9a-f]{40}$ || "$base_sha" =~ ^0+$ ]]; then
  echo "The worker OpenAPI check needs the exact base commit SHA." >&2
  exit 2
fi

reference="$(bash "$root/scripts/ci/published-php-server-reference.sh")"
if ! docker image inspect "$reference" >/dev/null 2>&1; then
  bash "$root/scripts/ci/pull-images.sh" "$reference"
fi

previous="$(mktemp)"
trap 'unlink "$previous"' EXIT
spec="resources/platform-protocol-specs/worker-protocol-api.openapi.yaml"
git -C "$root" show "${base_sha}:${spec}" > "$previous"

# Use the immutable reference's YAML parser without booting the Laravel app.
docker run --rm --init --name "$RESOURCE_SCOPE-parser" \
  --network none --read-only --cap-drop ALL --pids-limit 64 --cpus 0.5 --memory 192m \
  --user "$(id -u):$(id -g)" \
  --mount "type=bind,source=$root/scripts/ci,target=/validator,readonly" \
  --mount "type=bind,source=$previous,target=/previous.yaml,readonly" \
  --mount "type=bind,source=$root/$spec,target=/candidate.yaml,readonly" \
  --entrypoint php "$reference" /validator/check-worker-openapi-evolution.php --files /previous.yaml /candidate.yaml
