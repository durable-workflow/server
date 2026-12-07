#!/usr/bin/env python3
"""Check the installed Go reader against retained cross-SDK histories."""

import hashlib
import json
from urllib.error import HTTPError
from urllib.request import urlopen

from release_families import replay_release_families
from support import GO, SDK, api, check, command, docker_run, mount, result_directory, run_published_fixture

READER = "v0.14.1"
READER_REVISION = "769a052aae2e89ef1935fabd0c63c6910bb1c26d"
PHP_SERVER = (
    "durableworkflow/server:2.11.8@"
    "sha256:3848d5d5cd1b23bd2881e3fdecea64cc44b72e6fb812e577c2db6d0872d065dd"
)
CORPUS = "0bab6b9e35e0af2fc9b24abdd34ff824091b3f32"
CORPUS_URL = (
    f"https://raw.githubusercontent.com/durable-workflow/.github/{CORPUS}"
    "/conformance/cross-release-replay/sets"
)
CONTROL_QUEUE = "go-retained-activity-control"
PRODUCERS = {
    "embedded-php": ("workflow", "2.49.0"),
    "php": ("durable-workflow-sdk", "3.47.0"),
    "python": ("durable-workflow", "2.39.0"),
    "rust": ("durable-workflow", "5.6.0"),
}
FAMILIES = {
    "single-activity": ("activity-replay", {
        "embedded-php": "f8e685910c157b2152d0c9c1f592977cd52567387ef0198996826424bb95c977",
        "php": "5cbe5f8ffa8f8a21d397548d5f8cc1061f60a494aaee7bd54d368d8044b3e3a9",
        "python": "afb63493a3918b47b56265a3eef98d9f8c4c40f9dc93d91bbc2f20094d0c2be5",
        "rust": "9482031f519077a5e4a9acd387b659368d9f07cd6a42e147bbe4e6751c9e4887",
    }),
    "signal-wait": ("signal-replay", {
        "embedded-php": "a3f1fc31c15cf9b82655c25dc81ef441e6e89028556db5f8d3a7e6ca142a9c9c",
        "php": "c1a4e2007c835e8f7346c7c43aa6d4f879877b77bbf3fda5dcb5c7553811bdb6",
        "python": "d07e75f3e5d86992f5815e8a7b1c50a094f6cf5bdd96c7e83dd717409f3a2316",
        "rust": "5667a72ce305bfe3a5b2a64cc9211dc60c9cf6af2d668c17616c34b33a3e9ece",
    }),
    "condition-timeout": ("timeout-replay", {
        "php": "4d68c48d33a46e1f70888fe3308dfe0126a9157f5d0338670a3f4d3b87a512fd",
        "python": "5efff0a315dbf7bf5de74ea1288f5fd0e6d419a8a043b0c2feea87497d19db4c",
        "rust": "4e7a064d92978f19a3d875dfc36421f874e6dc713be3a5c54529dd2aec5acb35",
    }),
    "update-wait": ("update-replay", {
        "php": "ac79c04fa8d59fdebdbcfe055f548b5ef36d9e825bac3d6c5ff631c544ad9eef",
        "python": "f4ecb4257098ae955a785b7d8847574db5deece0535cb1f9dff1dd72e5d22a56",
        "rust": "23fd37f3675bdfafa58dfa6eed7e7a70d2ba3cec404d3f9522ac87644aa3e1e7",
    }),
    "saga-compensation": ("saga-replay", {
        "php": "516953fe218e12800e298b8697ede8900b1ad59bfb985f51202ff57530450218",
        "rust": "1dcd900be88c7205187b29172fda394eb5e30bab3320b39b55b543c85b4c4d0b",
    }),
}


def replay(name, binary, language, history, mode="activity-replay"):
    return json.loads(docker_run(
        name, "--network", "none", "--read-only", "--memory", "256m",
        "--mount", mount(binary, "/fixture", readonly=True),
        "--mount", mount(history, "/history.json", readonly=True),
        GO, "/fixture", mode, language, "/history.json", role="offline",
    ))


def verify_v2_checksum(env, export, embedded):
    # The dry run verifies v2 integrity before source eligibility.
    try:
        report = json.loads(api(env, "/api/workflows/import/embedded-v2?dry_run=1", data=export))
    except HTTPError as error:
        check(not embedded and error.code == 422, f"unexpected Native dry-run HTTP status {error.code}")
        report = json.loads(error.read())
    else:
        check(embedded, "embedded-only history intake accepted a standalone export")
    expected_errors = [] if embedded else ["workflow.source_runtime_unsupported"]
    check(report["dry_run"] and report["integrity"]["status"] == "ok"
          and report["integrity"]["integrity"]["checksum_matches"]
          and report["eligibility"]["eligible"] == embedded
          and [item["rule"] for item in report["eligibility"]["errors"]] == expected_errors,
          "Native did not verify the v2 checksum and expected source eligibility")
    return report["integrity"]["integrity"]["recomputed_checksum"]


def verify_php_v2_checksum(name, history):
    # The legacy HTTP dry run normalizes empty exception file names. The
    # offline command verifies the original bytes before Go reads them.
    report = json.loads(docker_run(
        name, "--network", "none", "--read-only", "--memory", "384m",
        "--tmpfs", "/tmp:mode=1777,size=32m", "--workdir", "/app",
        "--mount", mount(history, "/fixture.json", readonly=True), "--entrypoint", "php",
        PHP_SERVER, "artisan", "workflow:v2:replay-verify", "/fixture.json",
        "--skip-replay", "--json", role="offline",
    ))
    evidence = report["evidence"]
    checksum = report["integrity"]["integrity"]
    check(report["verdict"] == "ok" and evidence["integrity_checked"]
          and evidence["replay_skipped"] and checksum["checksum_matches"],
          "PHP did not verify the retained v2 checksum")
    return checksum["recomputed_checksum"]


def retained_case(name, binary, result, env, family, language):
    package, version = PRODUCERS[language]
    mode, digests = FAMILIES[family]
    embedded = language == "embedded-php"
    if embedded:
        mode = "activity-replay"
    url = f"{CORPUS_URL}/{language}/{package}/{version}/sqlite/{family}.json"
    with urlopen(url, timeout=15) as response:
        raw = response.read(2 << 20)
    digest = digests[language]
    check(hashlib.sha256(raw).hexdigest() == digest, f"{language} {family}: retained export digest mismatch")
    history = result / f"{language}-{family}.json"
    history.write_bytes(raw)
    if family == "saga-compensation":
        integrity = {"verified_php_v2_checksum": verify_php_v2_checksum(name, history),
                     "integrity_verifier_image": PHP_SERVER}
    else:
        integrity = {"verified_native_v2_checksum": verify_v2_checksum(env, raw, embedded)}
    observed = replay(name, binary, language, history, mode)
    if family == "single-activity" and language in {"php", "python"}:
        opening = json.loads(raw)["history_events"][5]
        check(opening["type"] == "ConditionWaitOpened" and opening["sequence"] == 6
              and opening["payload"]["condition_wait_resolution_clock_policy"] == "task_start_v1",
              f"{language}: retained condition policy differs from the baseline")
        check(observed == {"status": "pass",
                           "unbound_condition_control": "condition_wait_occurrence_history_mismatch"},
              f"{language}: bound replay or unbound identity control failed: {observed}")
    else:
        check(observed == {"status": "pass"}, f"{language} {family}: retained replay failed: {observed}")
    print(f"{language} {version} {family}: {observed['status']}", flush=True)
    return {"producer": language, "producer_version": version, "family": family, "history_url": url,
            "export_sha256": digest, **integrity, **observed}


def qualify(name, root, result, env):
    with urlopen(f"https://proxy.golang.org/{SDK}/@v/{READER}.info", timeout=15) as response:
        module = json.load(response)
    origin = module.get("Origin", {})
    check(module.get("Version") == READER and origin.get("Hash") == READER_REVISION
          and origin.get("Ref") == f"refs/tags/{READER}",
          "public Go module revision differs from the pinned release")
    binary = root / READER / "fixture"
    cases = [retained_case(name, binary, result, env, family, language)
             for family, (_, digests) in FAMILIES.items() for language in digests]
    cases, release_driver = replay_release_families(
        name, root, result, READER, CORPUS, CORPUS_URL, PRODUCERS, cases,
    )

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
        "verdict": "pass", "corpus_revision": CORPUS, "reader_source_revision": READER_REVISION,
        "cases": cases, "release_driver": release_driver,
        "native_control": {"run_id": run, "schema_version": 3,
                           "export_sha256": hashlib.sha256(raw).hexdigest(), "offline_replay": "pass"},
    }


if __name__ == "__main__":
    result = result_directory(__doc__)
    receipt = run_published_fixture(result, "activity-reader", (READER,), qualify, package="./activity")
    installed = receipt["installed"][READER]
    check(installed == receipt["release_driver"]["installed"], "retained readers used different Go modules")
    scenario = "go_retained_history_replay"
    shard = {
        "schema": "durable-workflow.v2.replay-conformance.sdk-go-shard",
        "runtime": "sdk-go", "outcome": "pass", "runner_blocked": False,
        "artifact_versions": {"sdk-go": READER.removeprefix("v")},
        "module": {**installed, "version": READER, "source_revision": READER_REVISION},
        "scenario_results": {scenario: {
            "scenario_id": scenario, "status": "pass",
            "observed_outputs": {
                "corpus_revision": CORPUS, "cases": receipt["cases"],
                "native_control": receipt["native_control"], "server": receipt["server"],
            },
        }},
    }
    (result / "go-replay-shard.json").write_text(json.dumps(shard, indent=2) + "\n")
    print(f"Retained histories replayed. Evidence in {result}")
