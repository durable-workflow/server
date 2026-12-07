#!/usr/bin/env python3
"""Verify that a fresh Go worker resumes a recorded compensation saga."""

import hashlib
import json
import subprocess

from support import GO, api, check, command, docker_run, mount, result_directory, run_published_fixture

VERSIONS = ("v0.13.0", "v0.14.0")
SERVER = (
    "ghcr.io/durable-workflow/server@"
    "sha256:8f5a372c60436a5ad2d2bc1b6333d16369f86c575cb1905e63daf607963fddca"
)
SERVER_REVISION = "ee87089061e9a78ae898c51a2cc1f4212ba01235"


def read_export(env, queue, run, file):
    raw = api(env, f"/api/workflows/{queue}/runs/{run}/history/export?schema_version=3")
    file.write_bytes(raw)
    export = json.loads(raw)
    check(export["schema_version"] == 3 and export["workflow"]["run_id"] == run
          and export["workflow"]["instance_id"] == queue
          and export["workflow"]["workflow_type"] == "fixture.saga-restart", f"{queue}: wrong parent export")
    return export, hashlib.sha256(raw).hexdigest()


def unique_event(export, kind, queue):
    matches = [event for event in export["history_events"] if event["type"] == kind]
    check(len(matches) == 1, f"{queue}: expected one {kind}")
    return matches[0]


def verify_checkpoint(export, queue):
    check(not export["history_complete"] and export["workflow"]["status"] == "waiting",
          f"{queue}: writer did not leave a waiting parent")
    child = unique_event(export, "ChildWorkflowScheduled", queue)
    failed = unique_event(export, "ChildRunFailed", queue)
    scheduled = unique_event(export, "ActivityScheduled", queue)
    compensation = unique_event(export, "ActivityCompleted", queue)
    wait = unique_event(export, "SignalWaitOpened", queue)
    check(failed["payload"]["failure_id"]
          and failed["payload"]["child_call_id"] == child["payload"]["child_call_id"]
          and failed["payload"]["child_workflow_run_id"] == child["payload"]["child_workflow_run_id"]
          and compensation["payload"]["activity_execution_id"] == scheduled["payload"]["activity_execution_id"]
          and compensation["payload"]["activity_type"] == "fixture.saga-restart.release"
          and failed["sequence"] < scheduled["sequence"] < compensation["sequence"] < wait["sequence"],
          f"{queue}: checkpoint is missing its child failure and compensation")
    turns = export["workflow_task_turns"]
    child_turn = [turn for turn in turns
                  if turn["history_start_sequence"] <= failed["sequence"] < scheduled["sequence"]
                  <= turn["history_end_sequence"]]
    check(len(child_turn) == 1, f"{queue}: compensation command was issued outside the child outcome turn")
    applications = export["workflow_task_turn_inputs"]
    applied = [item for item in applications if item["history_sequence"] == compensation["sequence"]]
    check(len(applied) == 1 and any(
        turn["turn_sequence"] == applied[0]["turn_sequence"]
        and turn["history_start_sequence"] <= compensation["sequence"] < wait["sequence"] <= turn["history_end_sequence"]
        for turn in turns
    ), f"{queue}: expected one compensation application on the turn that opened the signal wait")
    return {
        "failure_sequence": failed["sequence"], "child_outcome_turn": child_turn[0]["turn_sequence"],
        "compensation_sequence": compensation["sequence"], "compensation_turn": applied[0]["turn_sequence"],
        "wait_sequence": wait["sequence"],
    }


def run_lane(name, root, result, env, direction, writer, reader):
    queue = f"saga-restart-{direction}"
    cell = result / queue
    cell.mkdir()
    run = command(str(root / writer / "fixture"), "write", queue, env=env)
    checkpoint, checkpoint_sha = read_export(env, queue, run, cell / "checkpoint.json")
    checkpoint_events = verify_checkpoint(checkpoint, queue)
    live = command(str(root / reader / "fixture"), "resume", queue, run, env=env)
    check(live == "reservation released", f"{queue}: wrong resumed result")
    terminal, history_sha = read_export(env, queue, run, cell / "history.json")
    original, final = checkpoint["history_events"], terminal["history_events"]
    original_turns, final_turns = checkpoint["workflow_task_turns"], terminal["workflow_task_turns"]
    original_inputs, final_inputs = checkpoint["workflow_task_turn_inputs"], terminal["workflow_task_turn_inputs"]
    check(final[:len(original)] == original and terminal["history_complete"]
          and terminal["workflow"]["status"] == "completed"
          and final_turns[:len(original_turns)] == original_turns
          and final_inputs[:len(original_inputs)] == original_inputs, f"{queue}: resumed parent changed its checkpoint")
    signal = unique_event(terminal, "SignalApplied", queue)
    finished = unique_event(terminal, "WorkflowCompleted", queue)
    check(unique_event(terminal, "ChildRunFailed", queue)["sequence"] == checkpoint_events["failure_sequence"]
          and unique_event(terminal, "ActivityCompleted", queue)["sequence"] == checkpoint_events["compensation_sequence"]
          and checkpoint_events["wait_sequence"] < signal["sequence"] < finished["sequence"],
          f"{queue}: saga repeated its child or compensation on replay")
    applied = [item for item in final_inputs[len(original_inputs):] if item["history_sequence"] == signal["sequence"]]
    check(len(applied) == 1 and any(
        turn["turn_sequence"] == applied[0]["turn_sequence"]
        and turn["history_start_sequence"] <= signal["sequence"] < finished["sequence"] <= turn["history_end_sequence"]
        for turn in final_turns[len(original_turns):]
    ), f"{queue}: expected one signal application on the completing turn")
    offline = "pass"
    try:
        docker_run(
            name, "--network", "none", "--read-only", "--memory", "256m",
            "--mount", mount(root / reader / "fixture", "/fixture", readonly=True),
            "--mount", mount(cell / "history.json", "/history.json", readonly=True),
            GO, "/fixture", "offline", "/history.json", role="offline",
        )
    except subprocess.CalledProcessError as error:
        if error.returncode != 1:
            raise
        offline = "fail"
    return {
        "direction": direction, "writer": writer, "reader": reader, "run_id": run,
        "checkpoint_sha256": checkpoint_sha, "history_sha256": history_sha,
        **checkpoint_events, "live_result": live, "offline_replay": offline,
    }


def qualify(name, root, result, env):
    cases = [
        run_lane(name, root, result, env, direction, writer, reader)
        for direction, (writer, reader) in (("upgrade", VERSIONS), ("rollback", VERSIONS[::-1]))
    ]
    return {"verdict": "pass" if all(case["offline_replay"] == "pass" for case in cases) else "fail",
            "cases": cases}


if __name__ == "__main__":
    result = result_directory(__doc__)
    run_published_fixture(
        result, "saga-restart", VERSIONS, qualify, package="./saga",
        server_image=SERVER, server_version="3.38.3", server_revision=SERVER_REVISION,
    )
    receipt = json.loads((result / "receipt.json").read_text())
    print(f"Go saga restart verdict: {receipt['verdict']}. Evidence in {result}")
    if receipt["verdict"] != "pass":
        raise SystemExit(1)
