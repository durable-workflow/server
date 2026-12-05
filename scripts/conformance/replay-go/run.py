#!/usr/bin/env python3
"""Run the installed Go staged-patch fixture against a disposable Native Server."""

import hashlib
import json

from support import GO, api, check, command, docker_run, mount, result_directory, run_published_fixture

VERSIONS = ("v0.3.1", "v0.4.0")
CHANGE_ID = "fixture.version-marker"


def record_export(result, env, queue, run, file):
    raw = api(env, f"/api/workflows/{queue}/runs/{run}/history/export?schema_version=3")
    (result / file).write_bytes(raw)
    doc = json.loads(raw)
    check(doc["schema"] == "durable-workflow.v2.history-export" and doc["schema_version"] == 3,
          f"{queue}: expected portable schema 3 export")
    check(doc["workflow"]["run_id"] == run and doc["workflow"]["instance_id"] == queue
          and doc["workflow"]["workflow_type"] == CHANGE_ID, f"{queue}: unexpected exported workflow")
    return doc, hashlib.sha256(raw).hexdigest()


def run_lane(name, root, result, env, direction, writer, reader, branch):
    queue = f"version-marker-{direction}-{branch}"
    print(f"Running {queue} with {writer} → {reader}", flush=True)
    cell = result / queue
    cell.mkdir()
    run = command(str(root / writer / "fixture"), "write", queue, branch, env=env)
    checkpoint, checkpoint_sha = record_export(cell, env, queue, run, "checkpoint.json")
    events = checkpoint["history_events"]
    markers = [event for event in events if event["type"] == "VersionMarkerRecorded"]
    waits = [event for event in events if event["type"] == "SignalWaitOpened"]
    check(not checkpoint["history_complete"] and len(markers) == len(waits) == 1
          and markers[0]["sequence"] < waits[0]["sequence"]
          and checkpoint["workflow"]["status"] == "waiting", f"{queue}: invalid writer checkpoint")
    payload = markers[0]["payload"]
    expected = {"change_id": CHANGE_ID, "version": -1 if branch == "legacy" else 1,
                "min_supported": -1, "max_supported": 1, "sequence": 1, "staged_workflow_patch": True}
    check(all(payload.get(key) == val for key, val in expected.items()), f"{queue}: wrong version marker")

    live = command(str(root / reader / "fixture"), "resume", queue, branch, run, env=env)
    check(live == branch, f"{queue}: unexpected resumed branch")
    history, history_sha = record_export(cell, env, queue, run, "history.json")
    final = history["history_events"]
    tail = [event["type"] for event in final[len(events):]]
    check(final[:len(events)] == events and tail.count("SignalApplied") == 1
          and "VersionMarkerRecorded" not in tail and tail[-1:] == ["WorkflowCompleted"]
          and history["history_complete"] and history["workflow"]["status"] == "completed",
          f"{queue}: cold reader changed the replay history")

    docker_run(
        name, "--network", "none", "--read-only", "--memory", "256m",
        "--mount", mount(root / reader / "fixture", "/fixture", readonly=True),
        "--mount", mount(cell / "history.json", "/history.json", readonly=True),
        GO, "/fixture", "offline", "/history.json", role="offline",
    )
    return {
        "direction": direction, "writer": writer, "reader": reader, "marker": expected,
        "run_id": run, "checkpoint_sha256": checkpoint_sha, "history_sha256": history_sha,
        "terminal_sequence": final[-1]["sequence"], "live_result": live, "offline_replay": "pass",
    }


def qualify(name, root, result, env):
    cases = [
        run_lane(name, root, result, env, direction, writer, reader, branch)
        for direction, (writer, reader) in (("upgrade", VERSIONS), ("rollback", VERSIONS[::-1]))
        for branch in ("legacy", "patched")
    ]
    return {"verdict": "pass", "cases": cases}


if __name__ == "__main__":
    result = result_directory(__doc__)
    run_published_fixture(result, "version-marker", VERSIONS, qualify)
    print(f"Passed all four Go version-marker cases. Evidence in {result}")
