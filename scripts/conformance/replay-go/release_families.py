"""Run the published Go replay adapters for the remaining retained families."""

import hashlib
import io
import json
import shutil
import tarfile
from urllib.request import urlopen

from support import GO, build, check, docker_run, mount

DRIVER_URL = (
    "https://github.com/durable-workflow/sdk-go/releases/download/v0.14.0/"
    "go-retained-replay-v0.14.0.tar.gz"
)
DRIVER_SHA256 = "77831d79f19667441a8a23ed3d7a1952305cf957e4827ead04e7b42010db50f1"
DRIVER_PATH = "scripts/conformance/embedded_replay"
DRIVER_FILES = (
    "go.mod", "main.go", "version_candidate.go", "cmd/standalone_replay/main.go",
    "cmd/standalone_replay/python_saga.go",
)
FAMILIES = (
    "condition-timeout", "saga-compensation", "signal-wait", "single-activity", "update-wait", "version-marker",
)


def download(url, limit):
    with urlopen(url, timeout=15) as response:
        body = response.read(limit + 1)
    check(0 < len(body) <= limit, f"retained artifact outside its size bound: {url}")
    return body


def archive_file(archive, name):
    member = archive.getmember(name)
    check(member.isfile() and 0 < member.size <= 256 * 1024, f"invalid Go replay adapter member: {name}")
    with archive.extractfile(member) as body:
        return body.read()


def read_driver(root):
    blob = download(DRIVER_URL, 64 * 1024)
    check(hashlib.sha256(blob).hexdigest() == DRIVER_SHA256, "published replay adapter archive checksum differs")
    with tarfile.open(fileobj=io.BytesIO(blob), mode="r:gz") as archive:
        for name in DRIVER_FILES:
            target = root / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(archive_file(archive, f"{DRIVER_PATH}/{name}"))
        return json.loads(archive_file(archive, "evidence/all-retained-cases.json"))


def run_adapter(name, root, version, source, histories, package, variant, *args):
    identity = build(root, name, (version,), package, source_dir=source, variant=variant, tags="replay_candidate")
    return identity[version], docker_run(
        name, "--network", "none", "--read-only", "--memory", "256m",
        "--mount", mount(root / f"{version}{variant}" / "fixture", "/fixture", readonly=True),
        "--mount", mount(histories, "/history", readonly=True),
        GO, "/fixture", *args, role="offline",
    ).splitlines()


def replay_release_families(name, root, result, version, revision, corpus_url, producers, recorded):
    driver = root / "release-driver"
    index = read_driver(driver)
    check(index["corpus_revision"] == revision, "the replay adapter receipt names a different corpus")
    cases = {(case["producer"], case["family"]): case for case in recorded}
    indexed = {(case["producer"], case["family"]): case for case in index["cases"]}
    required = {(producer, family) for producer in producers for family in FAMILIES}
    check(len(index["cases"]) == len(required) and set(indexed) == required
          and all(row["server_runner"] or row["sdk_runner"] for row in indexed.values()),
          "the published replay adapter receipt does not cover every retained history")
    check(len(recorded) == len(cases) and set(cases) == {
        key for key, row in indexed.items() if row["server_runner"]
    }, "Server replay results differ from the expected producer and family set")

    folders = {}
    histories = root / "release-histories"
    for producer, (package, tag) in producers.items():
        folders[producer] = f"{producer}/{package}/{tag}/sqlite"
    for producer in ("embedded-php", "python"):
        folder = folders[producer]
        target = histories / folder / "manifest.json"
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(download(f"{corpus_url}/{folder}/manifest.json", 256 * 1024))

    expected_embedded = []
    expected_standalone = []
    for (producer, family), row in indexed.items():
        checksum = row["sha256"]
        case = cases.get((producer, family))
        if case is not None:
            check(case["export_sha256"] == checksum and case["status"] == "pass",
                  f"Server replay differs from the pinned {producer} {family} history")
        if not row["sdk_runner"]:
            continue
        path = f"{folders[producer]}/{family}.json"
        target = histories / path
        target.parent.mkdir(parents=True, exist_ok=True)
        raw = download(f"{corpus_url}/{path}", 2 * 1024 * 1024) if case is None else (
            result / f"{producer}-{family}.json"
        ).read_bytes()
        check(hashlib.sha256(raw).hexdigest() == checksum, f"retained history checksum differs: {path}")
        target.write_bytes(raw)
        if producer == "embedded-php":
            expected_embedded.append(f"PASS {family} sha256:{checksum}")
        else:
            expected_standalone.append(f"PASS {producer} {family} sha256:{checksum}")

    embedded_identity, embedded = run_adapter(
        name, root, version, driver, histories, ".", "-embedded", "-candidate", f"/history/{folders['embedded-php']}",
    )
    standalone_identity, standalone = run_adapter(
        name, root, version, driver, histories, "./cmd/standalone_replay", "-standalone", "/history",
    )
    check(embedded_identity == standalone_identity, "the two replay adapters used different Go modules")
    check(sorted(embedded) == sorted(expected_embedded) and sorted(standalone) == sorted(expected_standalone),
          "installed Go replay adapter did not report every expected history and checksum exactly once")

    for producer, family in sorted(required - set(cases)):
        filename = f"{producer}-{family}.json"
        path = f"{folders[producer]}/{family}.json"
        shutil.copyfile(histories / path, result / filename)
        row = indexed[producer, family]
        cases[producer, family] = {
            "producer": producer, "producer_version": producers[producer][1], "family": family,
            "history_url": f"{corpus_url}/{path}", "export_sha256": row["sha256"],
            "status": "pass", "verification": "pinned_go_release_adapter",
        }
    return [cases[key] for key in sorted(required)], {
        "url": DRIVER_URL, "sha256": DRIVER_SHA256, "installed": embedded_identity,
        "embedded": embedded, "standalone": standalone,
    }
