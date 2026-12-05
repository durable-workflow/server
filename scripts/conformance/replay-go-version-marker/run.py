#!/usr/bin/env python3
"""Run the installed Go staged-patch fixture against a disposable Native Server."""

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import secrets
import shutil
import subprocess
import tempfile
import time
from urllib.request import Request, urlopen

GO = "golang@sha256:dd1390438221f8eeb6ac8d2c298a22a55a7212a09d2e66bee100f6103e036d62"
SERVER = (
    "ghcr.io/durable-workflow/server@"
    "sha256:ad3e380dae77fefa0fb97410055d58bcab04170fee17a677e0d1cdc993d4a218"
)
SERVER_VERSION = "3.38.1"
SERVER_REVISION = "23b3deedae07e21cbc6097211bc5e88421f9e9db"
SDK = "go.durable-workflow.com/sdk"
VERSIONS = ("v0.3.1", "v0.4.0")
CHANGE_ID = "fixture.version-marker"
OWNER_LABEL = "org.durable-workflow.go-version-marker"
HERE = Path(__file__).resolve().parent


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def command(*args, env=None, timeout=60):
    return subprocess.check_output(args, env=env, text=True, timeout=timeout).strip()


def docker_run(scope, *options, role=None, detached=False, env=None, timeout=60):
    name = f"{scope}-{role}" if role else scope
    return command(
        "docker", "run", "--rm", "--name", name, "--platform", "linux/amd64",
        "--label", f"{OWNER_LABEL}={scope}",
        "--cpus", "2", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
        *(("-d",) if detached else ()), *options, env=env, timeout=timeout,
    )


def cleanup(scope):
    exact_names = f"name=^/{re.escape(scope)}(-build|-offline)?$"
    containers = ("docker", "container", "ls", "-aq", "--filter", exact_names)
    owned = command(*containers, "--filter", f"label={OWNER_LABEL}={scope}").splitlines()
    if owned:
        # A timed-out Docker client can leave its daemon-side container alive.
        # An auto-removal can race this cleanup, so check the final Docker state.
        subprocess.run(["docker", "container", "rm", "--force", *owned], capture_output=True,
                       check=False, timeout=15)
    check(not command(*containers), f"fixture containers remain for {scope}")


def mount(path, target, readonly=False):
    return f"type=bind,src={path},dst={target}" + (",readonly" if readonly else "")


def build(root, name):
    sums = (HERE / "go.sum").read_text().splitlines()
    installed = {}
    for version in VERSIONS:
        project = root / version
        project.mkdir()
        for file in ("go.mod", "go.sum", "main.go"):
            shutil.copyfile(HERE / file, project / file)
        module = project / "go.mod"
        module.write_text(module.read_text().replace(f"{SDK} v0.4.0", f"{SDK} {version}"))
        executable = f"/build/{version}/fixture"
        build_info = docker_run(
            name, "--user", f"{os.getuid()}:{os.getgid()}",
            "--mount", mount(root, "/build"), "-w", f"/build/{version}",
            "-e", "GOCACHE=/build/cache", "-e", "GOMODCACHE=/build/modules",
            "-e", "GOTOOLCHAIN=local", "-e", "GOENV=off", "-e", "CGO_ENABLED=0",
            "-e", "GOPROXY=https://proxy.golang.org", "-e", "GOSUMDB=sum.golang.org",
            GO, "sh", "-ec",
            'go build -mod=readonly -p=2 -trimpath -o "$1" .; go version -m "$1"',
            "build", executable, role="build", timeout=240,
        )
        toolchain = build_info.splitlines()[0].split()[-1]
        expected = next(line.split()[-1] for line in sums if line.startswith(f"{SDK} {version} "))
        dependencies = [line.split()[1:] for line in build_info.splitlines()
                        if line.split()[:2] == ["dep", SDK]]
        check(dependencies == [[SDK, version, expected]], f"unexpected SDK in {version} binary")
        installed[version] = {"module": SDK, "sum": expected, "go": toolchain}
    return installed


def api(env, path):
    req = Request(env["DW_ENDPOINT"] + path, headers={
        "Authorization": "Bearer " + env["DW_AUTH_TOKEN"],
        "X-Namespace": "default",
        "X-Durable-Workflow-Control-Plane-Version": "2",
    })
    with urlopen(req, timeout=3) as response:
        return response.read()


def wait_for_server(env):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        try:
            info = json.loads(api(env, "/api/cluster/info"))
            check(info.get("version") == SERVER_VERSION, "unexpected Native Server version")
            return
        except OSError:
            time.sleep(0.5)
    raise RuntimeError("Native Server failed to start")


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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--result-dir", type=Path, required=True)
    result = parser.parse_args().result_dir.resolve()
    check(platform.system() == "Linux" and platform.machine() == "x86_64",
          "this fixture uses the linux/amd64 release image and requires an x86-64 Linux host")
    result.mkdir(parents=True, exist_ok=True)
    check(not any(result.iterdir()), "result directory must be empty")
    scope = os.environ.get("DW_JOB_RESOURCE_PREFIX", "")
    check(not scope or re.fullmatch(r"[A-Za-z0-9_.-]{1,54}", scope), "invalid Docker resource scope")
    name = f"server-go-version-marker-{scope + '-' if scope else ''}{secrets.token_hex(4)}"
    env = dict(os.environ, DW_AUTH_TOKEN=secrets.token_urlsafe(32))
    started = datetime.now(timezone.utc).isoformat()

    with tempfile.TemporaryDirectory(prefix=name + "-") as work:
        root = Path(work)
        try:
            installed = build(root, name)
            server = docker_run(
                name, "--read-only", "--memory", "768m", "-p", "127.0.0.1::8080",
                "--tmpfs", "/app/database:uid=1000,gid=1000,mode=0750,size=64m",
                "--tmpfs", "/app/storage:uid=1000,gid=1000,mode=0750,size=64m",
                "--tmpfs", "/tmp:mode=1777,size=64m",
                "-e", "DB_CONNECTION=sqlite", "-e", "DW_BIND_ADDRESS=0.0.0.0:8080",
                "-e", "DW_AUTH_DRIVER=token", "-e", "DW_AUTH_TOKEN",
                "-e", "DW_WORKFLOW_TURN_ENROLLMENT=1", SERVER, detached=True, env=env,
            )
            env["DW_ENDPOINT"] = "http://" + command("docker", "port", server, "8080/tcp")
            wait_for_server(env)
            revision = command(
                "docker", "image", "inspect", SERVER, "--format",
                '{{index .Config.Labels "org.opencontainers.image.revision"}}',
            )
            check(revision == SERVER_REVISION, "unexpected Native Server source revision")
            cases = [
                run_lane(name, root, result, env, direction, writer, reader, branch)
                for direction, (writer, reader) in (("upgrade", VERSIONS), ("rollback", VERSIONS[::-1]))
                for branch in ("legacy", "patched")
            ]
        finally:
            cleanup(name)

    receipt = {
        "fixture": "go-version-marker", "verdict": "pass", "started_at": started,
        "finished_at": datetime.now(timezone.utc).isoformat(), "platform": "linux/amd64",
        "server": {"image": SERVER, "version": SERVER_VERSION, "revision": SERVER_REVISION},
        "builder_image": GO, "installed": installed, "cases": cases, "cleanup": "pass",
    }
    (result / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    print(f"Passed all four Go version-marker cases. Evidence in {result}")


if __name__ == "__main__":
    main()
