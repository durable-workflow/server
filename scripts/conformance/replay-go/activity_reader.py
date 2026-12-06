#!/usr/bin/env python3
"""Check the installed Go activity reader against the retained cross-SDK baseline."""

import hashlib
import json
from urllib.error import HTTPError
from urllib.request import urlopen

from support import GO, api, check, command, docker_run, mount, result_directory, run_published_fixture

READER = "v0.4.0"
CORPUS = "7f22eaf215c236385c7f1de254f793dc93781d5c"
CORPUS_URL = (
    f"https://raw.githubusercontent.com/durable-workflow/.github/{CORPUS}"
    "/conformance/cross-release-replay/sets"
)
CONTROL_QUEUE = "go-retained-activity-control"
CASES = (
    ("php", "durable-workflow-sdk", "3.47.0", "5cbe5f8ffa8f8a21d397548d5f8cc1061f60a494aaee7bd54d368d8044b3e3a9"),
    ("python", "durable-workflow", "2.39.0", "afb63493a3918b47b56265a3eef98d9f8c4c40f9dc93d91bbc2f20094d0c2be5"),
    ("rust", "durable-workflow", "5.6.0", "9482031f519077a5e4a9acd387b659368d9f07cd6a42e147bbe4e6751c9e4887"),
)


def replay(name, binary, language, history):
    return json.loads(docker_run(
        name, "--network", "none", "--read-only", "--memory", "256m",
        "--mount", mount(binary, "/fixture", readonly=True),
        "--mount", mount(history, "/history.json", readonly=True),
        GO, "/fixture", "activity-replay", language, "/history.json", role="offline",
    ))


def verify_v2_checksum(env, export):
    # These exports came from standalone Server. The legacy dry-run checks
    # v2 integrity before refusing that source on embedded-only intake.
    try:
        api(env, "/api/workflows/import/embedded-v2?dry_run=1", data=export)
    except HTTPError as error:
        check(error.code == 422, f"unexpected Native dry-run HTTP status {error.code}")
        report = json.loads(error.read())
    else:
        raise RuntimeError("embedded-only history intake accepted a standalone export")
    check(report["dry_run"] and report["integrity"]["status"] == "ok"
          and report["integrity"]["integrity"]["checksum_matches"]
          and [item["rule"] for item in report["eligibility"]["errors"]]
          == ["workflow.source_runtime_unsupported"],
          "Native did not verify the standalone v2 export checksum")
    return report["integrity"]["integrity"]["recomputed_checksum"]


def retained_case(name, binary, result, env, language, package, version, digest):
    url = f"{CORPUS_URL}/{language}/{package}/{version}/sqlite/single-activity.json"
    with urlopen(url, timeout=15) as response:
        raw = response.read(2 << 20)
    check(hashlib.sha256(raw).hexdigest() == digest, f"{language}: retained export digest mismatch")
    checksum = verify_v2_checksum(env, raw)
    history = result / f"{language}-single-activity.json"
    history.write_bytes(raw)
    observed = replay(name, binary, language, history)
    if language == "rust":
        check(observed == {"status": "pass"}, "retained Rust activity replay failed")
    else:
        opening = json.loads(raw)["history_events"][5]
        check(opening["type"] == "ConditionWaitOpened" and opening["sequence"] == 6
              and opening["payload"]["condition_wait_resolution_clock_policy"] == "task_start_v1",
              f"{language}: retained condition policy differs from the baseline")
        check(observed == {"status": "product-fail", "reason": "condition_wait_resolution_clock_unsupported",
                           "history_sequence": opening["sequence"]},
              f"{language}: expected the published reader's typed clock refusal, got {observed}")
    print(f"{language} {version}: {observed['status']}", flush=True)
    return {"producer": language, "producer_version": version, "history_url": url,
            "export_sha256": digest, "verified_native_v2_checksum": checksum, **observed}


def qualify(name, root, result, env):
    binary = root / READER / "fixture"
    cases = [retained_case(name, binary, result, env, *row) for row in CASES]

    run = command(str(binary), "activity-control", env=env)
    raw = api(env, f"/api/workflows/{CONTROL_QUEUE}/runs/{run}/history/export?schema_version=3")
    native = json.loads(raw)
    events = [event["type"] for event in native["history_events"]]
    check(native["schema_version"] == 3 and native["history_complete"]
          and events.count("ActivityCompleted") == 2 and events.count("SignalApplied") == 1
          and events[-1] == "WorkflowCompleted", "Native control did not complete its activity and signal path")
    history = result / "native-control.json"
    history.write_bytes(raw)
    check(replay(name, binary, "rust", history) == {"status": "pass"},
          "offline replay failed for the fresh Native control")

    return {
        "verdict": "non_passing", "baseline_matches": True, "corpus_revision": CORPUS,
        "cases": cases, "native_control": {"run_id": run, "schema_version": 3,
                                          "export_sha256": hashlib.sha256(raw).hexdigest(),
                                          "offline_replay": "pass"},
    }


if __name__ == "__main__":
    result = result_directory(__doc__)
    run_published_fixture(result, "activity-reader", (READER,), qualify)
    print(f"Activity reader baseline reproduced. Evidence in {result}")
