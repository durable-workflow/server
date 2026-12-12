"""Helpers shared by the Native perf harnesses (temporal_compare.py and
native_perf_smoke.py). Standard library only."""

from __future__ import annotations

import hashlib
import json
import math
import os
import subprocess
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

CONTROL_PLANE_VERSION = os.environ.get("DW_PERF_CONTROL_PLANE_VERSION", "2")
WORKER_PROTOCOL_VERSION = os.environ.get("DW_PERF_WORKER_PROTOCOL_VERSION", "1.2")


def runner_environment() -> str:
    return os.environ.get("DW_PERF_RUNNER_ENVIRONMENT") or os.environ.get("RUNNER_ENVIRONMENT", "")


def percentile(values: list[float], fraction: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    return round(ordered[max(0, math.ceil(len(ordered) * fraction) - 1)], 6)


def http_json(
    method: str,
    url: str,
    headers: dict[str, str],
    payload: dict[str, Any] | None = None,
    timeout_seconds: float = 20,
) -> tuple[int, Any]:
    data = None if payload is None else json.dumps(payload).encode("utf-8")
    request = urllib.request.Request(url, data=data, method=method)
    for key, value in headers.items():
        request.add_header(key, value)
    if payload is not None:
        request.add_header("Content-Type", "application/json")
    request.add_header("Accept", "application/json")

    try:
        with urllib.request.urlopen(request, timeout=timeout_seconds) as response:
            body = response.read().decode("utf-8")
            return response.status, json.loads(body) if body else {}
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        try:
            decoded = json.loads(body) if body else {}
        except json.JSONDecodeError:
            decoded = {"raw": body}
        return exc.code, decoded


def auth_headers(token: str, namespace: str, worker: bool = False) -> dict[str, str]:
    headers = {
        "Authorization": f"Bearer {token}",
        "X-Namespace": namespace,
    }

    if worker:
        headers["X-Durable-Workflow-Protocol-Version"] = WORKER_PROTOCOL_VERSION
    else:
        headers["X-Durable-Workflow-Control-Plane-Version"] = CONTROL_PLANE_VERSION

    return headers


def run_command(command: list[str], timeout: int = 30) -> subprocess.CompletedProcess[str]:
    return subprocess.run(command, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=timeout, check=False)


def command_output(command: list[str], timeout: int = 5) -> str:
    try:
        result = run_command(command, timeout=timeout)
    except Exception:  # noqa: BLE001
        return ""

    return result.stdout.strip() if result.returncode == 0 else ""


def tracked_working_tree_changes() -> list[str]:
    result = run_command(["git", "status", "--porcelain", "--untracked-files=no"], timeout=10)
    if result.returncode != 0:
        return ["git status failed"]

    return [line for line in result.stdout.splitlines() if line.strip()]


def file_sha256(path: Path) -> str:
    try:
        digest = hashlib.sha256()
        with path.open("rb") as handle:
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                digest.update(chunk)
        return digest.hexdigest()
    except OSError:
        return ""


def run_provenance() -> dict[str, Any]:
    """Source and GitHub Actions identity shared by the perf harnesses.

    The Temporal comparison race (temporal_compare.py) records the same fields.
    """
    tracked_changes = tracked_working_tree_changes()
    checked_out_sha = command_output(["git", "rev-parse", "HEAD"])
    github_sha = os.environ.get("GITHUB_SHA") or checked_out_sha

    return {
        "repository": os.environ.get("GITHUB_REPOSITORY") or command_output(["git", "config", "--get", "remote.origin.url"]),
        "ref": os.environ.get("GITHUB_REF") or command_output(["git", "rev-parse", "--abbrev-ref", "HEAD"]),
        "sha": github_sha,
        "checked_out_sha": checked_out_sha,
        "github_sha_matches_checked_out": github_sha == checked_out_sha,
        "workflow": os.environ.get("GITHUB_WORKFLOW", ""),
        "event_name": os.environ.get("GITHUB_EVENT_NAME", ""),
        "run_id": os.environ.get("GITHUB_RUN_ID", ""),
        "run_attempt": os.environ.get("GITHUB_RUN_ATTEMPT", ""),
        "job": os.environ.get("GITHUB_JOB", ""),
        "runner_name": os.environ.get("RUNNER_NAME", ""),
        "runner_os": os.environ.get("RUNNER_OS", ""),
        "runner_arch": os.environ.get("RUNNER_ARCH", ""),
        "runner_environment": runner_environment(),
        "tracked_working_tree_clean": len(tracked_changes) == 0,
        "tracked_working_tree_change_count": len(tracked_changes),
    }


def github_actions_provenance_present(provenance: dict[str, Any]) -> bool:
    required_fields = (
        "repository",
        "ref",
        "sha",
        "workflow",
        "event_name",
        "run_id",
        "run_attempt",
    )

    return all(str(provenance.get(field) or "").strip() for field in required_fields)
