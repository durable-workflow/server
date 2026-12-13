"""Install the published `dw` CLI release asset at an exact version.

Usage: python3 native-sdk-cli-install.py VERSION DIR

Downloads the release's standalone Linux binary for this machine and the
release's SHA256SUMS from GitHub Releases, refuses a binary whose digest is
not the one SHA256SUMS lists, and writes DIR/dw and DIR/release.json.
"""
import hashlib
import json
import os
import platform
import re
import sys
import urllib.request

REPOSITORY = "durable-workflow/cli"


def fetch(url):
    request = urllib.request.Request(url, headers={"User-Agent": "durable-workflow-conformance"})
    with urllib.request.urlopen(request, timeout=120) as response:
        return response.read()


def main():
    if len(sys.argv) != 3 or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", sys.argv[1]):
        print(__doc__, file=sys.stderr)
        return 2
    version, target = sys.argv[1], sys.argv[2]
    asset = {"x86_64": "dw-linux-x86_64", "aarch64": "dw-linux-aarch64"}.get(platform.machine())
    if asset is None:
        print(f"no dw release asset for {platform.machine()}", file=sys.stderr)
        return 1
    base = f"https://github.com/{REPOSITORY}/releases/download/{version}/"
    sums = fetch(base + "SHA256SUMS").decode()
    listed = {name: digest for digest, name in (line.split() for line in sums.splitlines() if line.strip())}
    binary = fetch(base + asset)
    digest = hashlib.sha256(binary).hexdigest()
    if listed.get(asset) != digest:
        print(f"{asset} {version}: sha256 {digest} is not the SHA256SUMS entry {listed.get(asset)}", file=sys.stderr)
        return 1
    os.makedirs(target, exist_ok=True)
    path = os.path.join(target, "dw")
    with open(path, "wb") as output:
        output.write(binary)
    os.chmod(path, 0o755)
    with open(os.path.join(target, "release.json"), "w", encoding="utf8") as output:
        json.dump({"repository": REPOSITORY, "version": version, "asset": asset, "sha256": digest,
                   "sha256sums_sha256": hashlib.sha256(sums.encode()).hexdigest(), "channel": "github-release"},
                  output, indent=2)
    return 0


if __name__ == "__main__":
    sys.exit(main())
