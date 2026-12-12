#!/usr/bin/env bash
# Runs the repository contract tests in tests/Unit/*.php with PHPUnit and
# symfony/yaml in the official PHP CLI image (php-contract-tools.sh), with no
# network and a read-only checkout.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
resource="${RESOURCE_SCOPE:-server-portable-contracts-$$}-contracts"
stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT
image="$(bash "$root/scripts/ci/php-contract-tools.sh" "$stage")"

tests=(
  WorkerProtocolOpenApiContractTest.php OpenApiDocumentEvolutionTest.php
  NativePublishedComposeContractTest.php PublishedServerAutoSelectionTest.php
  ReleaseImageContinuationTest.php ReleaseImageImmutabilityGuardTest.php
)

docker run --rm --init --name "$resource" --network none --read-only --cap-drop ALL \
  --security-opt no-new-privileges --pids-limit 64 --cpus 1 --memory 384m \
  --user "$(id -u):$(id -g)" --tmpfs /tmp:rw,exec,nodev,nosuid,size=32m \
  --mount "type=bind,source=$root,target=/workspace,readonly" \
  --mount "type=bind,source=$stage,target=/tools,readonly" \
  --mount "type=bind,source=$stage/jq,target=/usr/local/bin/jq,readonly" \
  --workdir /workspace --entrypoint php "$image" /tools/phpunit.phar \
  --bootstrap /tools/autoload.php --no-configuration --do-not-cache-result \
  --fail-on-warning --fail-on-skipped --no-progress --colors=never \
  "${tests[@]/#//workspace/tests/Unit/}"
