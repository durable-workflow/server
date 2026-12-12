#!/usr/bin/env bash
# Stages the PHP tools for the repository contract checks into STAGE and
# prints the PHP CLI image that runs them. Nothing here comes from a Durable
# Workflow Server image (Server #1727):
#   - the official PHP 8.4 CLI image, pinned by its index digest;
#   - PHPUnit's signed PHAR, symfony/yaml's release tarball and the
#     standalone jq release asset, each pinned by SHA-256;
#   - php-contract-autoload.php, which loads symfony/yaml from /tools/symfony-yaml.
# The checks then run in that image with no network.
#
# Usage: image=$(bash scripts/ci/php-contract-tools.sh STAGE)
set -euo pipefail

stage="${1:?Pass an empty staging directory.}"
image=mirror.gcr.io/library/php@sha256:150f2510d8d74a01a9dffa2fcaf1ec59050b9b8d6cf5c29ffa32b668f4fa0f01
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

download() {
  local url="$1" output="$2" sha256="$3"
  curl --disable --proto '=https' --proto-redir '=https' --fail --silent --show-error \
    --location --retry 3 --max-time 90 --output "$stage/$output" "$url"
  (cd "$stage" && printf '%s  %s\n' "$sha256" "$output" | sha256sum --check --strict >&2)
}

# Verified against the PHPUnit publisher key D8406D0D82947747293778314AA394086372C20A.
download https://phar.phpunit.de/phpunit-11.5.58.phar phpunit.phar \
  9d488cd5e62b8eea20dd50ea1e2b65ff6e3837183922f152c7264407f82c368e
download https://codeload.github.com/symfony/yaml/tar.gz/refs/tags/v8.2.1 symfony-yaml.tar.gz \
  3270fba9d8fdad81e630148e1cdd3685959396ed4079780b3bee711b011f8c97
mkdir "$stage/symfony-yaml"
tar --extract --gzip --file "$stage/symfony-yaml.tar.gz" --directory "$stage/symfony-yaml" \
  --strip-components 1 --no-same-owner --no-same-permissions --wildcards 'yaml-8.2.1/*.php'
rm -- "$stage/symfony-yaml.tar.gz"

# Match the standalone jq release asset to the Docker host's platform.
architecture="$(docker version --format '{{.Server.Arch}}')"
case "$architecture" in
  amd64) jq_sha256=b1c22172dd303f3be49e935aa56aa48a8b7a46e0bc838b4997d3bb451495870f ;;
  arm64) jq_sha256=8b85c817833814ddca00a144c33705546355afccf0cf39b188f3cdb48b852309 ;;
  *) echo "No PHP contract tools for $architecture." >&2; exit 2 ;;
esac
download "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-linux-$architecture" jq "$jq_sha256"
cp "$root/scripts/ci/php-contract-autoload.php" "$stage/autoload.php"
chmod -R a+rX "$stage"
chmod 755 "$stage/jq"

if ! docker image inspect "$image" >/dev/null 2>&1; then
  bash "$root/scripts/ci/pull-images.sh" "$image" >&2
fi
printf '%s\n' "$image"
