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
ADAPTER = "src/runtime/codec_regression_tests.rs"
FIXTURE_INVENTORY = "regression-corpus-policy.json"
FIXTURE_PATH = re.compile(r"tests/Fixtures/CodecRegression/[a-z0-9][a-z0-9_-]*\.json")
BOUNDARY_PATH = re.compile(r"src/(?:[a-z_][a-z0-9_]*/)*[a-z_][a-z0-9_]*\.rs")
SHA = re.compile(r"[a-f0-9]{40}")
ASSERTION_RECEIPT = "durable-workflow-native-codec-assertion/v1:"
PUBLIC_ASSERTIONS = {
    "round_trip": "workflow_input_envelope",
    "decode_reject": "workflow_input_refusal",
}


def require_commit(root, revision):
    if not SHA.fullmatch(revision):
        raise ValueError("the proof requires two exact, full commit SHAs")
    if subprocess.check_output(["git", "cat-file", "-t", "--", revision], cwd=root).strip() != b"commit":
        raise ValueError("the proof requires two exact, full commit SHAs")


def read_blob(root, revision, path):
    # Keep the object request off the command line and out of Git's option parser.
    response = subprocess.check_output(
        ["git", "cat-file", "--batch=%(objecttype) %(objectsize)", "-Z"],
        input=f"{revision}:{path}\0".encode("ascii"), cwd=root,
    )
    header, _, body = response.partition(b"\0")
    if header != f"blob {len(body) - 1}".encode("ascii") or not body.endswith(b"\0"):
        raise ValueError(f"expected one Git blob for {path} at {revision}")
    return body[:-1]


def require_ancestor(root, base, candidate):
    # A base is an ancestor exactly when the candidate excludes all revisions
    # reachable from the base. Only already validated commit IDs reach stdin.
    difference = subprocess.check_output(
        ["git", "rev-list", "--count", "--stdin"],
        input=f"{base}\n^{candidate}\n".encode("ascii"), cwd=root,
    )
    if difference.strip() != b"0":
        raise ValueError("the proof base must be an ancestor of the candidate")


def archive(root, revision, destination):
    with tempfile.TemporaryFile() as packed:
        subprocess.run(["git", "archive", "--format=tar", "--", revision], cwd=root, stdout=packed, check=True)
        packed.seek(0)
        with tarfile.open(fileobj=packed) as source:
            source.extractall(destination, filter="data")


def verify_assertion_result(result, label, receipt, should_pass):
    outcome = "pass" if should_pass else "fail"
    report = "test result: ok. 1 passed; 0 failed;" if should_pass else "test result: FAILED. 0 passed; 1 failed;"
    lines = result.stdout.splitlines()
    receipts = [line for line in lines if line.startswith(ASSERTION_RECEIPT)]
    reports = [line for line in lines if line.startswith("test result: ")]
    if (
        result.returncode != (0 if should_pass else 101)
        or receipts != [f"{receipt}:{outcome}"]
        or len(reports) != 1
        or not reports[0].startswith(report)
    ):
        raise ValueError(
            f"unexpected proof result for {label}; expected {receipt}:{outcome}\n"
            + "\n".join(lines[-24:])
        )
    return outcome


def crate_root(tree):
    """The Native crate root in an archived tree: the repository root, or
    rust/ in a revision from before the crate moved there."""
    legacy = tree / "rust"
    return legacy if (legacy / "Cargo.toml").is_file() else tree


def run_case(tree, target, fixture, receipt, should_pass):
    environment = {**os.environ, "DW_NATIVE_CODEC_PROOF_FIXTURE": fixture, "CARGO_INCREMENTAL": "0"}
    # Cargo can reuse a workspace binary across archived snapshots. Refresh
    # the Server package for each revision while keeping built dependencies.
    subprocess.run(
        ["cargo", "clean", "--locked", "--offline", "--target-dir", str(target),
         "--package", "durable-workflow-server"],
        cwd=crate_root(tree), env=environment, check=True, timeout=90,
    )
    result = subprocess.run(
        ["cargo", "test", "--locked", "--offline", "--jobs", "2", "--target-dir", str(target),
         "--lib", SUITE, "--", "--exact", "--nocapture", "--test-threads=1"],
        cwd=crate_root(tree), env=environment, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        text=True, timeout=1200,
    )
    return verify_assertion_result(result, tree.name, receipt, should_pass)


def load_fixture(root, base, candidate, fixture):
    if not FIXTURE_PATH.fullmatch(fixture):
        raise ValueError("the proof must reference a portable codec fixture")

    fixture_data = read_blob(root, candidate, fixture)
    case = json.loads(fixture_data)
    wire_digest = hashlib.sha256(base64.b64decode(case["framing"]["wire_base64"], validate=True)).hexdigest()
    assertion = PUBLIC_ASSERTIONS.get(case["failure_policy"]["operation"])
    if assertion is None:
        raise ValueError("the fixture must select a supported public codec assertion")
    receipt = f"{ASSERTION_RECEIPT}{case['id']}:{wire_digest}:{assertion}"
    inventory = read_blob(root, candidate, FIXTURE_INVENTORY)
    if read_blob(root, base, ADAPTER) != read_blob(root, candidate, ADAPTER):
        raise ValueError("qualify changes to the Native proof adapter before using it as evidence")
    return fixture_data, inventory, wire_digest, assertion, receipt


def load_previous_boundaries(root, base, candidate, boundaries):
    if not boundaries or len(boundaries) != len(set(boundaries)):
        raise ValueError("a proof must name each claimed boundary once")

    previous = {}
    for boundary in boundaries:
        if not BOUNDARY_PATH.fullmatch(boundary) or boundary.endswith("_tests.rs"):
            raise ValueError(f"invalid Native production boundary: {boundary}")
        original = read_blob(root, base, boundary)
        if original == read_blob(root, candidate, boundary):
            raise ValueError(f"the claimed boundary did not change: {boundary}")
        previous[boundary] = original
    return previous


def verify(root, base, candidate, fixture, boundaries, target, fetch=False):
    require_commit(root, base)
    require_commit(root, candidate)
    require_ancestor(root, base, candidate)
    fixture_data, inventory, wire_digest, assertion, receipt = load_fixture(root, base, candidate, fixture)
    previous = load_previous_boundaries(root, base, candidate, boundaries)

    with tempfile.TemporaryDirectory(prefix="native-codec-proof-") as temporary:
        directory = Path(temporary)
        receipts = {}
        snapshots = [("candidate", candidate, None), ("defective-base", base, None)]
        snapshots.extend((f"reverted-{number}", candidate, path) for number, path in enumerate(boundaries, 1))
        for label, revision, boundary in snapshots:
            tree = directory / label
            archive(root, revision, tree)
            if fetch and boundary is None:
                subprocess.run(["cargo", "fetch", "--locked"], cwd=crate_root(tree), check=True, timeout=240)
            if revision == base:
                fixture_copy = tree / fixture
                fixture_copy.parent.mkdir(parents=True, exist_ok=True)
                fixture_copy.write_bytes(fixture_data)
                (tree / FIXTURE_INVENTORY).write_bytes(inventory)
            if boundary is not None:
                (tree / boundary).write_bytes(previous[boundary])
            receipts[label] = {"revision": revision, "reverted_boundary": boundary,
                               "result": run_case(tree, target, fixture, receipt, label == "candidate")}
    return {"base": base, "candidate": candidate, "fixture": fixture,
            "wire_sha256": wire_digest, "assertion": assertion, "runs": receipts}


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
