#!/usr/bin/env python3
"""Docker Hub maintenance for durableworkflow/server.

Subcommands:
  overview          Push DOCKERHUB.md and the short description to Docker Hub.
  retention-plan    List the tags the retention policy would delete (no changes).
  retention-apply   Delete those tags. Requires --confirm delete.

Retention policy (see docs/dockerhub-tag-retention.md):
  - Never delete: non-numeric tags (latest), major and minor aliases, any 2.x
    tag (the retired PHP Server's tags stay, as its retirement notice promises),
    tags listed in --keep.
  - 3.x and later patches: keep the newest patch of every minor, every patch
    pushed in the last --recent-days days, and the newest --keep-newest patches.
  - 0.x patches: keep only the newest patch of every minor.
  - Pre-releases (X.Y.Z-rc.N, -beta.N): delete once the final X.Y.Z exists,
    unless pushed in the last --recent-days days.

Credentials come from DOCKERHUB_USERNAME and DOCKERHUB_TOKEN and are only sent
to hub.docker.com.
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import re
import sys
import urllib.error
import urllib.request

HUB = "https://hub.docker.com"
PATCH = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")
PRE = re.compile(r"^(\d+)\.(\d+)\.(\d+)-([0-9A-Za-z.-]+)$")
ALIAS = re.compile(r"^\d+(\.\d+)?$")


def parse_time(value: str) -> dt.datetime:
    return dt.datetime.fromisoformat(value.replace("Z", "+00:00"))


def _recent(tags, now, recent_days):
    return {
        t["name"]
        for t in tags
        if t.get("last_updated") and (now - parse_time(t["last_updated"])).days < recent_days
    }


def _patch_facts(tags, keep_newest):
    patches = sorted(
        (tuple(map(int, m.groups())), t["name"]) for t in tags if (m := PATCH.match(t["name"]))
    )
    newest_of_minor = {}
    for version, name in patches:
        newest_of_minor[version[:2]] = name
    current = [name for version, name in patches if version[0] >= 3]
    newest = set(current[-keep_newest:]) if keep_newest > 0 else set()
    return set(newest_of_minor.values()), {name for _, name in patches}, newest


def _patch_deletable(name, major, protected, recent, newest):
    if major == 2 or name in protected:
        return False
    return not (major >= 3 and (name in recent or name in newest))


def _prerelease_deletable(match, name, finals, recent):
    final = ".".join(match.groups()[:3])
    return int(match.group(1)) != 2 and final in finals and name not in recent


def plan(tags, now, recent_days=30, keep_newest=10, keep=()):
    """Return (delete, kept) lists of tag names. `tags` is [{name, last_updated}]."""
    keep = set(keep)
    recent = _recent(tags, now, recent_days)
    protected, finals, newest = _patch_facts(tags, keep_newest)
    delete, kept = [], []
    for t in tags:
        name = t["name"]
        doomed = False
        if name in keep or not name[:1].isdigit() or ALIAS.match(name):
            doomed = False
        elif m := PATCH.match(name):
            doomed = _patch_deletable(name, int(m.group(1)), protected, recent, newest)
        elif m := PRE.match(name):
            doomed = _prerelease_deletable(m, name, finals, recent)
        (delete if doomed else kept).append(name)
    return sorted(delete), sorted(kept)


class Hub:
    def __init__(self, repo: str, username: str | None, token: str | None):
        self.repo = repo
        self.jwt = None
        if username and token:
            body = json.dumps({"username": username, "password": token}).encode()
            req = urllib.request.Request(
                f"{HUB}/v2/users/login", data=body, headers={"Content-Type": "application/json"}
            )
            with urllib.request.urlopen(req, timeout=60) as resp:
                self.jwt = json.load(resp)["token"]

    def _request(self, method, url, body=None):
        headers = {"Content-Type": "application/json", "User-Agent": "durable-workflow-ci"}
        if self.jwt:
            headers["Authorization"] = f"Bearer {self.jwt}"
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        with urllib.request.urlopen(req, timeout=60) as resp:
            raw = resp.read()
            return json.loads(raw) if raw else None

    def tags(self):
        url = f"{HUB}/v2/repositories/{self.repo}/tags?page_size=100"
        out = []
        while url:
            try:
                page = self._request("GET", url)
            except urllib.error.HTTPError as err:
                # Docker Hub can advertise a next page past the end of a shrinking list.
                if err.code == 404 and out:
                    break
                raise
            out += [{"name": t["name"], "last_updated": t.get("last_updated")} for t in page["results"]]
            url = page.get("next")
        return out

    def delete_tag(self, name):
        self._request("DELETE", f"{HUB}/v2/repositories/{self.repo}/tags/{name}/")

    def update_overview(self, short, full):
        self._request(
            "PATCH",
            f"{HUB}/v2/repositories/{self.repo}/",
            {"description": short, "full_description": full},
        )


OVERVIEW_FILE = "DOCKERHUB.md"
SHORT_DESCRIPTION_FILE = "DOCKERHUB.short.txt"


def sync_overview(hub):
    with open(OVERVIEW_FILE, encoding="utf-8") as fh:
        full = fh.read()
    with open(SHORT_DESCRIPTION_FILE, encoding="utf-8") as fh:
        short = fh.read().strip()
    if len(short) > 100:
        sys.exit(f"short description is {len(short)} characters; Docker Hub allows 100")
    if len(full) > 25000:
        sys.exit(f"overview is {len(full)} characters; Docker Hub allows 25000")
    hub.update_overview(short, full)
    print(f"overview updated ({len(full)} characters)")


def report(tags, delete, kept):
    lines = [f"{len(tags)} tags: keep {len(kept)}, delete {len(delete)}"]
    lines += [f"delete {name}" for name in delete]
    print("\n".join(lines))
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as fh:
            fh.write("```\n" + "\n".join(lines)[:60000] + "\n```\n")


def apply(hub, delete, max_deletes):
    if len(delete) > max_deletes:
        sys.exit(f"refusing to delete {len(delete)} tags (limit {max_deletes})")
    failed = 0
    for name in delete:
        try:
            hub.delete_tag(name)
        except urllib.error.HTTPError as err:
            failed += 1
            print(f"failed {name}: HTTP {err.code}", file=sys.stderr)
    print(f"deleted {len(delete) - failed}, failed {failed}")
    if failed:
        sys.exit(1)


def main(argv=None):
    p = argparse.ArgumentParser()
    p.add_argument("command", choices=["overview", "retention-plan", "retention-apply"])
    p.add_argument("--repo", default="durableworkflow/server")
    p.add_argument("--recent-days", type=int, default=30)
    p.add_argument("--keep-newest", type=int, default=10)
    p.add_argument("--keep", action="append", default=[])
    p.add_argument("--confirm", default="")
    p.add_argument("--max-deletes", type=int, default=1000)
    args = p.parse_args(argv)

    user, token = os.environ.get("DOCKERHUB_USERNAME"), os.environ.get("DOCKERHUB_TOKEN")
    if args.command != "retention-plan" and not (user and token):
        sys.exit("DOCKERHUB_USERNAME and DOCKERHUB_TOKEN are required")
    if args.command == "retention-apply" and args.confirm != "delete":
        sys.exit("retention-apply needs --confirm delete")
    hub = Hub(args.repo, user, token)

    if args.command == "overview":
        sync_overview(hub)
        return
    tags = hub.tags()
    delete, kept = plan(tags, dt.datetime.now(dt.timezone.utc), args.recent_days, args.keep_newest, args.keep)
    report(tags, delete, kept)
    if args.command == "retention-apply":
        apply(hub, delete, args.max_deletes)


if __name__ == "__main__":
    main()
