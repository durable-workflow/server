#!/usr/bin/env bash
set -euo pipefail

manifest="$(dirname "$0")/ci-database-images.tsv"
copy_image=quay.io/skopeo/stable:v1.25.1-immutable@sha256:497c4983a5dd1bfb85d953edabb534f6d34ddee7db19871d45a3f8eff0173281
mode=${1:-plan}
case "$mode" in
    plan) ;;
    publish|verify)
        [[ "${GITHUB_ACTIONS:-}" == true && "${GITHUB_REPOSITORY:-}" == durable-workflow/server &&
           "${GITHUB_REF:-}" == refs/heads/main && "${GITHUB_EVENT_NAME:-}" == workflow_dispatch ]] || {
            echo 'Registry operations require the Server main manual workflow.' >&2; exit 2;
        }
        [[ "${GITHUB_RUN_ID:-}" =~ ^[0-9]+$ && "${GITHUB_RUN_ATTEMPT:-}" =~ ^[0-9]+$ &&
           "${GITHUB_JOB:-}" == "$mode" &&
           "${RESOURCE_SCOPE:-}" == "server-ci-database-copy-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB" ]] || {
            echo 'Registry operations require the exact run, attempt and job scope.' >&2; exit 2;
        }
        ;;
    *) echo 'Expected plan, publish or verify.' >&2; exit 2 ;;
esac

run_copy_tool() {
    local input=()
    if [[ "$1" == login ]]; then input=(--interactive); fi
    docker run --rm "${input[@]}" --pull never --name "$RESOURCE_SCOPE" \
        --mount "type=bind,source=$scratch,target=/mirror" --entrypoint /usr/bin/skopeo "$copy_image" "$@"
}

copy_digest() {
    local source=$1 destination=$2 digest=$3 existing
    if existing=$(run_copy_tool inspect --no-tags --authfile /mirror/auth.json --format '{{.Digest}}' "docker://$destination" 2>/dev/null); then
        [[ "$existing" == "$digest" ]] || { echo "Refusing to replace $destination ($existing)." >&2; return 1; }
    else
        run_copy_tool copy --all --preserve-digests --dest-authfile /mirror/auth.json \
            "docker://$source" "docker://$destination"
    fi
}

if [[ "$mode" == publish ]]; then
    : "${CI_REGISTRY_TOKEN:?Missing scoped package write token}" "${GITHUB_ACTOR:?Missing actor}"
    umask 077
    scratch=$(mktemp -d)
    cleanup() {
        if [[ -f "$scratch/auth.json" ]]; then rm -- "$scratch/auth.json"; fi
        rmdir -- "$scratch"
    }
    trap cleanup EXIT
    docker pull --quiet "$copy_image"
    printf '%s' "$CI_REGISTRY_TOKEN" | run_copy_tool login --authfile /mirror/auth.json \
        --username "$GITHUB_ACTOR" --password-stdin ghcr.io
fi

while IFS=$'\t' read -r image digest extra; do
    case "$image" in
        mariadb|mysql|postgres|python) ;;
        *) echo 'Unexpected CI image name.' >&2; exit 2 ;;
    esac
    [[ -z "$extra" && "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || { echo 'Expected a single SHA-256 image digest.' >&2; exit 2; }
    source="docker.io/library/$image@$digest"
    destination="ghcr.io/durable-workflow/ci-$image"
    case "$mode" in
        plan) printf '%s -> %s@%s\n' "$source" "$destination" "$digest" ;;
        publish) copy_digest "$source" "$destination:sha256-${digest#sha256:}" "$digest" ;;
        verify)
            hash=$(docker buildx imagetools inspect --raw "$destination@$digest" | sha256sum)
            [[ "sha256:${hash%% *}" == "$digest" ]]
            docker pull --quiet "$destination@$digest"
            ;;
    esac
done < "$manifest"
