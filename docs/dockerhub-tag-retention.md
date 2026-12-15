# Docker Hub tag retention

`durableworkflow/server` on Docker Hub had more than 1,000 tags. Each release
adds a patch tag and moves its minor and major aliases, and the 0.2.x series
left over 600 patch tags. The
[Docker Hub maintenance workflow](../.github/workflows/dockerhub-maintenance.yml)
applies this policy. It is a dry run unless dispatched with action
`retention-apply` and confirm `delete`.

**Always kept**
- `latest` and every other non-numeric tag;
- major and minor aliases such as `3` and `3.58`;
- every 2.x tag, including pre-releases. These are the retired PHP Server's
  tags, which its [retirement notice](security/retired-php-server-2026-11-13.md)
  says stay unchanged.

**Native (3.x and later) patches.** The workflow keeps the newest patch of every
minor, every patch pushed in the last 30 days, and the newest 10 patches
overall. It deletes the others.

**0.x patches.** The workflow keeps only the newest patch of every minor.

**Pre-releases** (`X.Y.Z-rc.N`, `-beta.N`). The workflow deletes them once the
final `X.Y.Z` exists, unless they were pushed in the last 30 days.

Deleting a tag breaks `docker pull` for anyone pinned to it. To keep a specific
tag, pass `--keep <tag>` to `scripts/ci/dockerhub_maintenance.py`. GHCR
(`ghcr.io/durable-workflow/server`) is unaffected by this policy.

The page text comes from `DOCKERHUB.md` and `DOCKERHUB.short.txt`. Editing a
repository's description also needs Delete scope, so with the current token
the `overview` action gets HTTP 403. After changing either file, paste it into
Docker Hub through the browser helper. Once a token with Delete scope is
stored, dispatch `overview` instead.

**Credentials.** The workflow uses `DOCKERHUB_USERNAME` and `DOCKERHUB_TOKEN`.
As of 2026-12-15 that token is scoped Read & Write. That's enough for
`retention-plan`, but `retention-apply` gets HTTP 403 on
delete. Until a token with Delete scope replaces it, run `retention-plan` and
delete the listed tags in the Docker Hub UI.
