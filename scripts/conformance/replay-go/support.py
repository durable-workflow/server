"""Shared published-artifact setup for Go replay fixtures."""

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
OWNER_LABEL = "org.durable-workflow.go-replay"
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


def build(root, name, versions, package, *, source_dir=HERE, variant="", tags=""):
    sums = (HERE / "go.sum").read_text().splitlines()
    installed = {}
    for version in versions:
        project = root / f"{version}{variant}"
        project.mkdir()
        for source in (source_dir / "go.mod", *source_dir.rglob("*.go")):
            target = project / source.relative_to(source_dir)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, target)
        shutil.copyfile(HERE / "go.sum", project / "go.sum")
        executable = f"/build/{project.name}/fixture"
        build_info = docker_run(
            name, "--user", f"{os.getuid()}:{os.getgid()}",
            "--mount", mount(root, "/build"), "-w", f"/build/{project.name}",
            "-e", "GOCACHE=/build/cache", "-e", "GOMODCACHE=/build/modules",
            "-e", "GOTOOLCHAIN=local", "-e", "GOENV=off", "-e", "GOWORK=off", "-e", "CGO_ENABLED=0",
            "-e", "GOPROXY=https://proxy.golang.org", "-e", "GOSUMDB=sum.golang.org",
            GO, "sh", "-ec",
            'go mod edit -require="$3"; go build -mod=readonly -tags "$4" -p=2 -trimpath -o "$1" "$2"; go version -m "$1"',
            "build", executable, package, f"{SDK}@{version}", tags, role="build", timeout=240,
        )
        toolchain = build_info.splitlines()[0].split()[-1]
        expected = next(line.split()[-1] for line in sums if line.startswith(f"{SDK} {version} "))
        dependencies = [line.split()[1:] for line in build_info.splitlines()
                        if line.split()[:2] == ["dep", SDK]]
        check(dependencies == [[SDK, version, expected]], f"unexpected SDK in {version} binary")
        archive = root / "modules/cache/download" / SDK / "@v" / f"{version}.zip"
        installed[version] = {
            "module": SDK, "sum": expected, "go": toolchain,
            "module_zip_sha256": hashlib.sha256(archive.read_bytes()).hexdigest(),
        }
    return installed


def api(env, path, data=None):
    req = Request(env["DW_ENDPOINT"] + path, data=data, headers={
        "Authorization": "Bearer " + env["DW_AUTH_TOKEN"],
        "Content-Type": "application/json",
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


def result_directory(description):
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument("--result-dir", type=Path, required=True)
    result = parser.parse_args().result_dir.resolve()
    check(platform.system() == "Linux" and platform.machine() == "x86_64",
          "this fixture uses the linux/amd64 release image and requires an x86-64 Linux host")
    result.mkdir(parents=True, exist_ok=True)
    check(not any(result.iterdir()), "result directory must be empty")
    return result


def run_published_fixture(result, fixture, versions, qualify, package="."):
    scope = os.environ.get("DW_JOB_RESOURCE_PREFIX", "")
    check(not scope or re.fullmatch(r"[A-Za-z0-9_.-]{1,54}", scope), "invalid Docker resource scope")
    name = f"server-go-{fixture}-{scope + '-' if scope else ''}{secrets.token_hex(4)}"
    env = dict(os.environ, DW_AUTH_TOKEN=secrets.token_urlsafe(32))
    started = datetime.now(timezone.utc).isoformat()

    with tempfile.TemporaryDirectory(prefix=name + "-") as work:
        root = Path(work)
        try:
            installed = build(root, name, versions, package)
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
            outcomes = qualify(name, root, result, env)
        finally:
            cleanup(name)

    receipt = {
        "fixture": f"go-{fixture}", "started_at": started,
        "finished_at": datetime.now(timezone.utc).isoformat(), "platform": "linux/amd64",
        "server": {"image": SERVER, "version": SERVER_VERSION, "revision": SERVER_REVISION},
        "builder_image": GO, "installed": installed, "cleanup": "pass", **outcomes,
    }
    (result / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    return receipt
