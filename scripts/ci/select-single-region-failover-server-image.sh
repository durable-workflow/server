#!/usr/bin/env sh

# Select the public Native Server image for the single-region failover
# rehearsal. The rehearsal runs the Native topology only: a PHP Server 2.x
# tag is refused here, and the runner refuses a PHP image named by digest.
set -eu

requested_image="${REQUESTED_IMAGE:-}"

if [ -n "$requested_image" ]; then
    case "$requested_image" in
        *@sha256:*) ;;
        *:2.*|*:2)
            printf '%s\n' "The failover rehearsal runs Native 3.x images only: $requested_image" >&2
            exit 1
            ;;
    esac
    printf '%s\n' "$requested_image"
    exit 0
fi

release_tag="$(for candidate in $(git tag --list --sort=-version:refname); do
    if printf '%s' "$candidate" | grep -Eq '^([3-9]|[1-9][0-9]+)\.[0-9]+\.[0-9]+$'; then
        printf '%s\n' "$candidate"
        break
    fi
done)"

if [ -z "$release_tag" ]; then
    printf '%s\n' 'No exact stable Native release tag is available for the failover rehearsal.' >&2
    exit 1
fi

printf 'ghcr.io/durable-workflow/server:%s\n' "$release_tag"
