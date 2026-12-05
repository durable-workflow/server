#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
resource="${RESOURCE_SCOPE:-server-portable-contracts-$$}-contracts"
platform="$(docker version --format '{{.Server.Os}}/{{.Server.Arch}}')"
reference="$(bash "$root/scripts/ci/published-php-server-reference.sh" "$platform")"
stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT

download() {
  local url="$1" output="$2" sha256="$3"
  curl --disable --proto '=https' --proto-redir '=https' --fail --silent --show-error \
    --location --retry 3 --max-time 90 --output "$stage/$output" "$url"
  (cd "$stage" && printf '%s  %s\n' "$sha256" "$output" | sha256sum --check --strict)
}

# Verified against the PHPUnit publisher key D8406D0D82947747293778314AA394086372C20A.
download https://phar.phpunit.de/phpunit-11.5.58.phar phpunit.phar \
  9d488cd5e62b8eea20dd50ea1e2b65ff6e3837183922f152c7264407f82c368e

# Match the standalone jq release asset to the reference container's platform.
architecture="${platform#linux/}"
case "$architecture" in
  amd64) jq_sha256=b1c22172dd303f3be49e935aa56aa48a8b7a46e0bc838b4997d3bb451495870f ;;
  arm64) jq_sha256=8b85c817833814ddca00a144c33705546355afccf0cf39b188f3cdb48b852309 ;;
  *) echo "No portable contract tools for $platform." >&2; exit 2 ;;
esac
download "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-linux-$architecture" jq "$jq_sha256"
chmod 755 "$stage/jq"
chmod 644 "$stage/phpunit.phar"

if ! docker image inspect "$reference" >/dev/null 2>&1; then
  bash "$root/scripts/ci/pull-images.sh" "$reference"
fi

tests=(
  NativeReadyOriginSchemaTest.php NativeStorageBindingSchemaTest.php NativeScopedDispatchSchemaTest.php
  NativePostgresScopedDispatchSchemaTest.php WorkerProtocolOpenApiContractTest.php OpenApiDocumentEvolutionTest.php
  NativePublishedComposeContractTest.php PublishedServerAutoSelectionTest.php
  NexusContractTest.php NamespaceConformanceRunnerContractTest.php NamespaceRuntimeContractTest.php
  SchedulesConformanceRunnerContractTest.php
  ServerParitySdkDirectionResponseSummaryTest.php ServerParitySdkQueryTransportTest.php
  ServerParitySdkUpdateTransportTest.php ServerParityLockPressureRetryTest.php ServerParityManyUpdatesRetryTest.php
  ServerParityReadyAgeRestartDiagnosticsTest.php ServerParityLargeCommandBatchesProbeTest.php
  ReleaseImageContinuationTest.php ReleaseImageImmutabilityGuardTest.php
  ServerPerfHarnessContractTest.php
)

docker run --rm --init --name "$resource" --network none --read-only --cap-drop ALL \
  --security-opt no-new-privileges --pids-limit 64 --cpus 1 --memory 384m \
  --user "$(id -u):$(id -g)" --tmpfs /tmp:rw,exec,nodev,nosuid,size=32m \
  --mount "type=bind,source=$root,target=/workspace,readonly" \
  --mount "type=bind,source=$stage/phpunit.phar,target=/tools/phpunit.phar,readonly" \
  --mount "type=bind,source=$stage/jq,target=/usr/local/bin/jq,readonly" \
  --workdir /workspace --entrypoint php "$reference" /tools/phpunit.phar \
  --bootstrap /app/vendor/autoload.php --no-configuration --do-not-cache-result \
  --fail-on-warning --fail-on-skipped --no-progress --colors=never \
  "${tests[@]/#//workspace/tests/Unit/}"
