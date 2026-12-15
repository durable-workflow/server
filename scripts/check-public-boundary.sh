#!/usr/bin/env bash
set -euo pipefail

root="${1:-.}"
cd "$root"

status=0

pattern_from_hex() {
  local hex="$1"
  local output=""
  local byte

  while [[ -n "$hex" ]]; do
    byte="${hex:0:2}"
    hex="${hex:2}"
    output+=$(printf '%b' "\\x$byte")
  done

  printf '%s' "$output"
}

file_patterns=(
  "$(pattern_from_hex 7a6f72706f726174696f6e2f)"
  "$(pattern_from_hex 2f686f6d652f7673636f6465)"
  "$(pattern_from_hex 2f686f6d652f6c61622f776f726b73706163652d6871)"
  "$(pattern_from_hex 5b63726f73732d7265706f2066726f6d20)"
)

metadata_patterns=(
  "${file_patterns[@]}"
  "$(pattern_from_hex 4c6f6f702d49443a)"
  "$(pattern_from_hex 2e746d702f6c6f6f70732f)"
  "$(pattern_from_hex 6c6f6f702d72756e6e6572)"
  "$(pattern_from_hex 4064757261626c652d776f726b666c6f772e6c6f63616c)"
)

pathspec=(
  .
  ':!.git'
  ':!vendor'
  ':!node_modules'
  ':!build'
  ':!dist'
  ':!coverage'
  ':!storage'
  ':!bootstrap/cache'
  ':!public/build'
  ':!var'
)

# Claude project-local settings are personal configuration and must never be
# tracked (durable-workflow/.github#355). Only the path is printed; the file is
# never read.
while IFS= read -r -d '' file; do
  case "$file" in
    .claude/settings.local.json | */.claude/settings.local.json)
      printf 'public-boundary: refused tracked %s\n' "$file" >&2
      status=1
      ;;
  esac
done < <(git ls-files -z)

for pattern in "${file_patterns[@]}"; do
  while IFS=: read -r file line _; do
    [[ -n "${file:-}" ]] || continue
    printf 'public-boundary: forbidden file content at %s:%s\n' "$file" "$line" >&2
    status=1
  done < <(git grep -n -I -F -e "$pattern" -- "${pathspec[@]}" || true)
done

# --- CI image registry guard (begin) ---------------------------------------
# Our CI and automation pull Durable Workflow images from GHCR
# (ghcr.io/durable-workflow/<name>), so Docker Hub pull counts reflect outside
# users and CI is not rate-limited. Docker Hub stays the documented public
# address. Any Docker Hub reference to an image GHCR also publishes fails here
# unless its file is in scripts/ci/dockerhub-image-allowlist.txt: release
# push and Docker Hub verification paths, and reader-facing files that CI
# overrides through an image variable. Waterline is not on GHCR yet, so it is
# not matched.
dockerhub_ci_image='(^|[^A-Za-z0-9._/])((docker|index\.docker|registry-1\.docker)\.io/)?durableworkflow\\?/(server|sample-app-devcontainer)([^A-Za-z0-9_-]|$)'
dockerhub_ci_scope=(
  .github
  scripts
  ':(glob)**/*compose*.yml'
  ':(glob)**/*compose*.yaml'
  ':(glob)**/Dockerfile*'
  ':(exclude,glob)**/*.md'
)
dockerhub_ci_allow=()
if [[ -f scripts/ci/dockerhub-image-allowlist.txt ]]; then
  while IFS= read -r allowed || [[ -n "$allowed" ]]; do
    allowed="${allowed%%#*}"
    allowed="${allowed//[[:space:]]/}"
    if [[ -n "$allowed" ]]; then
      dockerhub_ci_allow+=(":(exclude,literal)$allowed")
    fi
  done < scripts/ci/dockerhub-image-allowlist.txt
fi
while IFS=: read -r file line _; do
  [[ -n "${file:-}" ]] || continue
  printf 'public-boundary: CI pulls Durable Workflow images from ghcr.io/durable-workflow, not Docker Hub, at %s:%s\n' "$file" "$line" >&2
  status=1
done < <(git grep -n -I -E -e "$dockerhub_ci_image" -- "${dockerhub_ci_scope[@]}" "${dockerhub_ci_allow[@]}" || true)
# --- CI image registry guard (end) -----------------------------------------

if [[ -n "${PUBLIC_BOUNDARY_GIT_RANGE:-}" ]]; then
  read -r -a rev_args <<< "$PUBLIC_BOUNDARY_GIT_RANGE"
else
  rev_args=(-1 HEAD)
fi

if commit_list="$(git rev-list "${rev_args[@]}" 2>/dev/null)" && [[ -n "$commit_list" ]]; then
  mapfile -t commits <<< "$commit_list"
  for commit in "${commits[@]}"; do
    metadata="$(git show -s --format='%an <%ae>%n%s%n%b' "$commit")"

    for pattern in "${metadata_patterns[@]}"; do
      if grep -Fq -- "$pattern" <<< "$metadata"; then
        printf 'public-boundary: forbidden commit metadata at %s\n' "${commit:0:12}" >&2
        status=1
        break
      fi
    done
  done
else
  printf 'public-boundary: unable to inspect commit metadata range: %s\n' "${PUBLIC_BOUNDARY_GIT_RANGE:-HEAD}" >&2
  status=1
fi

exit "$status"
