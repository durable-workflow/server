#!/usr/bin/env python3
"""Bounded-growth smoke for the Native Server (Server #1727).

Drives a short, fixed workload against a running Native Server and checks
that it stays inside fixed bounds:

- workers long-poll every (namespace, task queue) pair and complete each
  workflow task they lease, heartbeating with their registration token;
- a bounded pool starts the configured number of workflows across the pairs;
- a sampler reads /api/health latency and the server container's memory.

The run fails unless enough workflows complete, no start fails, health stays
fast, and the server's memory stays under its ceiling, including after the
workload drains. It writes summary.json and summary.md to the output
directory. Standard library only.

Usage: native_perf_smoke.py --base-url URL --token TOKEN --container ID
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))

from perf_common import auth_headers, http_json, percentile, run_provenance  # noqa: E402

WORKFLOW_TYPE = "perf.native.smoke"
MEMORY_UNITS = {"B": 1, "KiB": 1024, "MiB": 1024**2, "GiB": 1024**3, "kB": 1000, "MB": 1000**2, "GB": 1000**3}


def parse_memory(text: str) -> int | None:
    """Parses the used side of `docker stats` MemUsage, such as `41.2MiB / 7.7GiB`."""
    match = re.match(r"\s*([0-9.]+)\s*([A-Za-z]+)", text.split("/")[0])
    if not match or match.group(2) not in MEMORY_UNITS:
        return None
    return int(float(match.group(1)) * MEMORY_UNITS[match.group(2)])


CONTAINER_REFERENCE = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}")


def container_reference(value: str) -> str:
    """Accepts only a Docker container ID or name, never an option."""
    if not CONTAINER_REFERENCE.fullmatch(value):
        raise argparse.ArgumentTypeError("expected a Docker container ID or name")
    return value


def output_directory(value: str) -> Path:
    """Accepts only a directory inside the working directory, such as build/perf."""
    base = Path.cwd().resolve()
    path = (base / value).resolve()
    if path != base and not path.is_relative_to(base):
        raise argparse.ArgumentTypeError(f"--output must stay inside {base}")
    return path


def container_memory(container: str) -> int | None:
    match = CONTAINER_REFERENCE.fullmatch(container)
    if not match:
        return None
    reference = match.group(0)
    try:
        result = subprocess.run(
            ["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", "--", reference],
            capture_output=True, text=True, timeout=20, check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    return parse_memory(result.stdout) if result.returncode == 0 else None


def evaluate(summary: dict[str, Any], limits: dict[str, float]) -> list[str]:
    """Returns the failed bounds; an empty list passes."""
    failures = []
    workflows = summary["workflows"]
    if workflows["start_errors"]:
        failures.append(f"{workflows['start_errors']} workflow starts failed")
    ratio = workflows["completed"] / workflows["requested"] if workflows["requested"] else 0.0
    if ratio < limits["min_completion_ratio"]:
        failures.append(f"completion ratio {ratio:.4f} is below {limits['min_completion_ratio']}")
    health = summary["health"]
    if not health["samples"]:
        failures.append("no health samples")
    elif health["failures"]:
        failures.append(f"{health['failures']} health probes failed")
    elif (health["max_seconds"] or 0) > limits["max_health_latency_seconds"]:
        failures.append(f"health latency {health['max_seconds']}s exceeds {limits['max_health_latency_seconds']}s")
    memory = summary["memory"]
    ceiling = limits["max_server_memory_mb"] * 1024 * 1024
    if not memory["samples"]:
        failures.append("no server memory samples")
    elif memory["max_bytes"] > ceiling:
        failures.append(f"server memory peaked at {memory['max_bytes'] / 1048576:.1f} MiB, above {limits['max_server_memory_mb']} MiB")
    if memory.get("final_bytes") is None:
        failures.append("no server memory sample after the workload drained")
    elif memory["final_bytes"] > ceiling:
        failures.append(f"server memory after drain is {memory['final_bytes'] / 1048576:.1f} MiB, above {limits['max_server_memory_mb']} MiB")
    return failures


class Worker(threading.Thread):
    def __init__(self, base_url: str, token: str, namespace: str, queue: str, stop: threading.Event, counters: dict[str, int], lock: threading.Lock) -> None:
        super().__init__(daemon=True)
        self.base_url, self.token, self.namespace, self.queue = base_url, token, namespace, queue
        self.worker_id = f"native-smoke-{namespace}-{queue}-{uuid.uuid4().hex[:8]}"
        self.stop, self.counters, self.lock = stop, counters, lock
        self.registration_token = ""
        self.last_heartbeat = 0.0

    def call(self, path: str, body: dict[str, Any], timeout: float = 20) -> tuple[int, Any]:
        return http_json("POST", f"{self.base_url}{path}", auth_headers(self.token, self.namespace, worker=True), body, timeout)

    def register(self) -> None:
        status, body = self.call("/api/worker/register", {
            "worker_id": self.worker_id, "task_queue": self.queue, "runtime": "python",
            "sdk_version": "native-perf-smoke", "supported_workflow_types": [WORKFLOW_TYPE],
        })
        if status not in (200, 201):
            raise RuntimeError(f"register {self.worker_id}: HTTP {status}: {body}")
        self.registration_token = str(body.get("registration_token") or "")
        self.last_heartbeat = time.monotonic()

    def heartbeat(self) -> None:
        if time.monotonic() - self.last_heartbeat < 5:
            return
        status, _ = self.call("/api/worker/heartbeat", {
            "worker_id": self.worker_id, "registration_token": self.registration_token,
        })
        if status != 200:
            self.count("heartbeat_errors")
        self.last_heartbeat = time.monotonic()

    def count(self, name: str) -> None:
        with self.lock:
            self.counters[name] = self.counters.get(name, 0) + 1

    def complete(self, task: dict[str, Any]) -> None:
        # Native accepts no JSON result: echo the task's Avro arguments.
        command: dict[str, Any] = {"type": "complete_workflow"}
        arguments = task.get("arguments")
        if isinstance(arguments, dict) and arguments.get("codec") == "avro":
            command["result"] = arguments
        status, body = self.call(f"/api/worker/workflow-tasks/{task['task_id']}/complete", {
            "lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"],
            "registration_token": self.registration_token, "commands": [command],
        })
        if status == 200 and isinstance(body, dict) and body.get("run_status") == "completed":
            self.count("completed")
        else:
            self.count("complete_errors")

    def run(self) -> None:
        while not self.stop.is_set():
            try:
                self.heartbeat()
                status, body = self.call("/api/worker/workflow-tasks/poll", {
                    "worker_id": self.worker_id, "task_queue": self.queue,
                    "poll_request_id": uuid.uuid4().hex,
                }, timeout=70)
                self.count("polls")
                task = body.get("task") if isinstance(body, dict) else None
                if status != 200:
                    self.count("poll_errors")
                    time.sleep(0.5)
                    continue
                if isinstance(task, dict):
                    self.complete(task)
            except (OSError, ValueError):
                self.count("transport_errors")
                time.sleep(0.5)


def sample(base_url: str, container: str, stop: threading.Event, interval: float, health: list[float | None], memory: list[int]) -> None:
    while not stop.is_set():
        started = time.monotonic()
        try:
            status, body = http_json("GET", f"{base_url}/api/health", {}, None, 10)
            ok = status == 200 and isinstance(body, dict) and body.get("status") == "serving"
        except (OSError, ValueError):
            ok = False
        health.append(round(time.monotonic() - started, 6) if ok else None)
        used = container_memory(container)
        if used is not None:
            memory.append(used)
        stop.wait(interval)


def wait_ready(base: str, seconds: float) -> bool:
    deadline = time.monotonic() + seconds
    while time.monotonic() <= deadline:
        try:
            if http_json("GET", f"{base}/api/ready", {}, None, 5)[0] == 200:
                return True
        except (OSError, ValueError):
            pass
        time.sleep(1)
    return False


def create_namespaces(base: str, token: str, namespaces: list[str]) -> bool:
    for namespace in namespaces:
        status, body = http_json("POST", f"{base}/api/namespaces", auth_headers(token, "default"),
                                 {"name": namespace, "description": "Native perf smoke", "retention_days": 1})
        if status not in (201, 409):
            print(f"namespace {namespace}: HTTP {status}: {body}", file=sys.stderr)
            return False
    return True


def summarize(args: argparse.Namespace, workload: dict[str, Any], counters: dict[str, int], start_latencies: list[float],
              start_errors: list[str], health: list[float | None], memory: list[int], final_memory: int | None) -> dict[str, Any]:
    healthy = [value for value in health if value is not None]
    summary = {
        "schema": "durable-workflow.native-perf-smoke/v1",
        "provenance": run_provenance(),
        "workload": workload,
        "workflows": {
            "requested": args.workflows, "started": len(start_latencies), "start_errors": len(start_errors),
            "start_error_examples": start_errors[:5], "completed": counters.get("completed", 0),
            "start_p50_seconds": percentile(start_latencies, 0.50), "start_p95_seconds": percentile(start_latencies, 0.95),
        },
        "workers": {name: counters.get(name, 0) for name in ("polls", "poll_errors", "complete_errors", "heartbeat_errors", "transport_errors")},
        "health": {
            "samples": len(health), "failures": len(health) - len(healthy),
            "p95_seconds": percentile(healthy, 0.95), "max_seconds": max(healthy, default=None),
        },
        "memory": {
            "samples": len(memory), "max_bytes": max(memory, default=0),
            "first_bytes": memory[0] if memory else None, "final_bytes": final_memory,
        },
        "limits": {
            "min_completion_ratio": args.min_completion_ratio,
            "max_health_latency_seconds": args.max_health_latency_seconds,
            "max_server_memory_mb": args.max_server_memory_mb,
        },
    }
    summary["failures"] = evaluate(summary, summary["limits"])
    summary["outcome"] = "fail" if summary["failures"] else "pass"
    return summary


def mib(value: int | None) -> str:
    return "n/a" if value is None else f"{value / 1048576:.1f} MiB"


def write_report(output: Path, summary: dict[str, Any], requested: int, ceiling_mb: float) -> None:
    output.mkdir(parents=True, exist_ok=True)
    (output / "summary.json").write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    workflows, health, memory = summary["workflows"], summary["health"], summary["memory"]
    lines = [
        "## Native perf smoke", "",
        f"- Outcome: **{summary['outcome']}**",
        f"- Workflows: {workflows['completed']}/{requested} completed, {workflows['start_errors']} start errors",
        f"- Start latency p50/p95: {workflows['start_p50_seconds']}s / {workflows['start_p95_seconds']}s",
        f"- Health: {health['samples']} samples, max {health['max_seconds']}s",
        f"- Server memory: peak {mib(memory['max_bytes'])}, after drain {mib(memory['final_bytes'])} (ceiling {ceiling_mb:g} MiB)",
    ]
    lines += [f"- Failure: {failure}" for failure in summary["failures"]]
    (output / "summary.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print("\n".join(lines))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--base-url", required=True)
    parser.add_argument("--token", required=True)
    parser.add_argument("--container", required=True, type=container_reference, help="server container ID or name for docker stats")
    parser.add_argument("--output", type=output_directory, default="build/perf")
    parser.add_argument("--workflows", type=int, default=1000)
    parser.add_argument("--namespaces", type=int, default=4)
    parser.add_argument("--task-queues", type=int, default=8)
    parser.add_argument("--start-concurrency", type=int, default=8)
    parser.add_argument("--deadline-seconds", type=int, default=600)
    parser.add_argument("--drain-seconds", type=int, default=15)
    parser.add_argument("--sample-interval-seconds", type=float, default=1.0)
    parser.add_argument("--min-completion-ratio", type=float, default=0.98)
    parser.add_argument("--max-health-latency-seconds", type=float, default=3.0)
    parser.add_argument("--max-server-memory-mb", type=float, default=128)
    args = parser.parse_args(argv)
    base = args.base_url.rstrip("/")

    if not wait_ready(base, 120):
        print("server did not become ready", file=sys.stderr)
        return 1
    namespaces = [f"perf-{index}" for index in range(max(1, args.namespaces))]
    if not create_namespaces(base, args.token, namespaces):
        return 1
    pairs = [(namespaces[index % len(namespaces)], f"perf-queue-{index}") for index in range(max(1, args.task_queues))]

    stop, sampler_stop, lock = threading.Event(), threading.Event(), threading.Lock()
    counters: dict[str, int] = {}
    workers = [Worker(base, args.token, namespace, queue, stop, counters, lock) for namespace, queue in pairs]
    for worker in workers:
        worker.register()
    health: list[float | None] = []
    memory: list[int] = []
    sampler = threading.Thread(target=sample, args=(base, args.container, sampler_stop, args.sample_interval_seconds, health, memory), daemon=True)
    sampler.start()
    for worker in workers:
        worker.start()

    start_latencies: list[float] = []
    start_errors: list[str] = []

    def start(index: int) -> None:
        namespace, queue = pairs[index % len(pairs)]
        began = time.monotonic()
        status, body = http_json("POST", f"{base}/api/workflows", auth_headers(args.token, namespace), {
            "workflow_id": f"native-smoke-{index}-{uuid.uuid4().hex[:8]}", "workflow_type": WORKFLOW_TYPE,
            "task_queue": queue, "input": [index],
        }, 30)
        with lock:
            if status in (200, 201) and isinstance(body, dict) and body.get("run_id"):
                start_latencies.append(time.monotonic() - began)
            else:
                start_errors.append(f"HTTP {status}: {str(body)[:200]}")

    began = time.monotonic()
    with ThreadPoolExecutor(max_workers=max(1, args.start_concurrency)) as pool:
        list(pool.map(start, range(args.workflows)))
    started_seconds = time.monotonic() - began
    run_deadline = began + args.deadline_seconds
    while time.monotonic() < run_deadline:
        with lock:
            if counters.get("completed", 0) >= len(start_latencies):
                break
        time.sleep(0.5)
    workload_seconds = time.monotonic() - began
    # Idle workers keep polling while the server drains its per-request state.
    time.sleep(max(0, args.drain_seconds))
    stop.set()
    sampler_stop.set()
    sampler.join(timeout=30)
    final_memory = container_memory(args.container)

    summary = summarize(args, {
        "namespaces": len(namespaces), "task_queues": len(pairs), "workers": len(workers),
        "start_concurrency": args.start_concurrency, "start_seconds": round(started_seconds, 3),
        "workload_seconds": round(workload_seconds, 3),
    }, counters, start_latencies, start_errors, health, memory, final_memory)
    write_report(args.output, summary, args.workflows, args.max_server_memory_mb)
    return 0 if not summary["failures"] else 1


if __name__ == "__main__":
    sys.exit(main())
