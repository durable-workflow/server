#!/usr/bin/env bash
# Prints the identity of the committed Native crate: the SHA-256 of
# `git ls-tree -r --full-tree HEAD` over the paths in native-crate-paths.txt.
# Producers and consumers of native build artifacts compare this value.
set -euo pipefail
root=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
mapfile -t paths < "$root/scripts/ci/native-crate-paths.txt"
git -C "$root" ls-tree -r --full-tree HEAD -- "${paths[@]}" | sha256sum | cut -d' ' -f1
