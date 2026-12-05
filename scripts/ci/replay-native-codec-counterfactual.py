#!/usr/bin/env python3
"""Run one portable Native codec proof on the candidate, base and boundary reversions."""

import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile

SUITE = "runtime::codec_regression_tests::native_executes_the_versioned_server_codec_corpus"
ADAPTER = "rust/src/runtime/codec_regression_tests.rs"
FIXTURE_INVENTORY = "regression-corpus-policy.json"
FIXTURE_PATH = re.compile(r"tests/Fixtures/CodecRegression/[a-z0-9][a-z0-9_-]*\.json")
BOUNDARY_PATH = re.compile(r"rust/src/(?:[a-z_][a-z0-9_]*/)*[a-z_][a-z0-9_]*\.rs")
SHA = re.compile(r"[a-f0-9]{40}")


def git(root, *args):
    return subprocess.check_output(["git", *args], cwd=root)


def archive(root, revision, destination):
    with tempfile.TemporaryFile() as packed:
        subprocess.run(["git", "archive", "--format=tar", revision], cwd=root, stdout=packed, check=True)
        packed.seek(0)
        with tarfile.open(fileobj=packed) as source:
            source.extractall(destination, filter="data")


def run_case(tree, target, fixture, token, should_pass):
    environment = {**os.environ, "DW_NATIVE_CODEC_PROOF_FIXTURE": fixture, "CARGO_INCREMENTAL": "0"}
    # Cargo can reuse a workspace binary across archived snapshots. Refresh
    # the Server package for each revision while keeping built dependencies.
    subprocess.run(
        ["cargo", "clean", "--locked", "--offline", "--target-dir", str(target),
         "--package", "durable-workflow-server"],
        cwd=tree / "rust", env=environment, check=True, timeout=90,
    )
    result = subprocess.run(
        ["cargo", "test", "--locked", "--offline", "--jobs", "2", "--target-dir", str(target),
         "--lib", SUITE, "--", "--exact", "--nocapture", "--test-threads=1"],
        cwd=tree / "rust", env=environment, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        text=True, timeout=1200,
    )
    report = f"test result: {'ok. 1 passed; 0 failed' if should_pass else 'FAILED. 0 passed; 1 failed'};"
    if result.returncode != (0 if should_pass else 101) or report not in result.stdout or token not in result.stdout:
        raise ValueError(f"unexpected proof result for {tree.name}\n" + "\n".join(result.stdout.splitlines()[-24:]))
    return "pass" if should_pass else "fail"


def verify(root, base, candidate, fixture, boundaries, target, fetch=False):
    for revision in (base, candidate):
        if not SHA.fullmatch(revision) or git(root, "rev-parse", "--verify", f"{revision}^{{commit}}").decode().strip() != revision:
            raise ValueError("the proof requires two exact, full commit SHAs")
    git(root, "merge-base", "--is-ancestor", base, candidate)
    if not FIXTURE_PATH.fullmatch(fixture):
        raise ValueError("the proof must reference a portable codec fixture")
    if not boundaries or len(boundaries) != len(set(boundaries)):
        raise ValueError("a proof must name each claimed boundary once")

    fixture_data = git(root, "show", f"{candidate}:{fixture}")
    case = json.loads(fixture_data)
    wire_digest = hashlib.sha256(base64.b64decode(case["framing"]["wire_base64"], validate=True)).hexdigest()
    token = f"durable-workflow-native-codec-proof/v1:{case['id']}:{wire_digest}"
    inventory = git(root, "show", f"{candidate}:{FIXTURE_INVENTORY}")
    adapter = git(root, "show", f"{base}:{ADAPTER}")
    if adapter != git(root, "show", f"{candidate}:{ADAPTER}"):
        raise ValueError("qualify changes to the Native proof adapter before using it as evidence")

    previous = {}
    for boundary in boundaries:
        if not BOUNDARY_PATH.fullmatch(boundary) or boundary.endswith("_tests.rs"):
            raise ValueError(f"invalid Native production boundary: {boundary}")
        original = git(root, "show", f"{base}:{boundary}")
        if original == git(root, "show", f"{candidate}:{boundary}"):
            raise ValueError(f"the claimed boundary did not change: {boundary}")
        previous[boundary] = original

    with tempfile.TemporaryDirectory(prefix="native-codec-proof-") as temporary:
        directory = Path(temporary)
        receipts = {}
        snapshots = [("candidate", candidate, None), ("defective-base", base, None)]
        snapshots.extend((f"reverted-{number}", candidate, path) for number, path in enumerate(boundaries, 1))
        for label, revision, boundary in snapshots:
            tree = directory / label
            archive(root, revision, tree)
            if fetch and boundary is None:
                subprocess.run(["cargo", "fetch", "--locked"], cwd=tree / "rust", check=True, timeout=240)
            if revision == base:
                fixture_copy = tree / fixture
                fixture_copy.parent.mkdir(parents=True, exist_ok=True)
                fixture_copy.write_bytes(fixture_data)
                (tree / FIXTURE_INVENTORY).write_bytes(inventory)
            if boundary is not None:
                (tree / boundary).write_bytes(previous[boundary])
            receipts[label] = {"revision": revision, "reverted_boundary": boundary,
                               "result": run_case(tree, target, fixture, token, label == "candidate")}
    return {"base": base, "candidate": candidate, "fixture": fixture, "wire_sha256": wire_digest, "runs": receipts}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", required=True)
    parser.add_argument("--candidate", required=True)
    parser.add_argument("--fixture", required=True)
    parser.add_argument("--boundary", action="append", required=True)
    parser.add_argument("--target-dir", required=True, type=Path)
    parser.add_argument("--fetch", action="store_true")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    print(json.dumps(verify(root, args.base, args.candidate, args.fixture, args.boundary,
                            args.target_dir.resolve(), fetch=args.fetch)))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
