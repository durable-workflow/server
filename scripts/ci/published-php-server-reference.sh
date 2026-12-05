#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
platform="${1:-}"
if [[ -z "$platform" ]]; then
  platform="$(docker version --format '{{.Server.Os}}/{{.Server.Arch}}')"
fi
reference="$repo_root/tests/Fixtures/ServerParityBaselines/php-2.11.8.json"
if ! image="$(jq -er --arg platform "$platform" '.server.images[$platform] | strings | sub("^durableworkflow/server@"; "ghcr.io/durable-workflow/server@")' "$reference")"; then
  echo "No published PHP Server reference for platform $platform." >&2
  exit 2
fi
if [[ ! "$image" =~ ^ghcr.io/durable-workflow/server@sha256:[0-9a-f]{64}$ ]]; then
  echo "The PHP Server reference must identify an exact GHCR image." >&2
  exit 2
fi
printf '%s\n' "$image"
