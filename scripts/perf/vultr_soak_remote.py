#!/usr/bin/env python3
"""Runs multi-replica chaos soaks against PostgreSQL, MySQL, and/or SQLite on a Docker host.

Intended to run on a disposable Vultr VM launched by
`scripts/perf/run-vultr-soak-chaos.sh`, or locally on any Linux/macOS Docker host.
Uses only pinned database images from `benchmarks/temporal-compare/images.lock.json`
and invokes `scripts/perf/soak_chaos.py` directly against two live Native Server
replicas per relational backend (one replica for SQLite) while injecting rolling
replica SIGKILL restarts, worker token rotation, and duplicate/conflict retries.

Standard library only.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import secrets
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
IMAGES_LOCK = ROOT / "benchmarks" / "temporal-compare" / "images.lock.json"
SOAK_SCRIPT = Path(__file__).resolve().parent / "soak_chaos.py"
OUTPUT_ROOT = ROOT / "build" / "soak-chaos"

sys.path.insert(0, str(Path(__file__).resolve().parent))
from perf_common import http_json  # noqa: E402

VALID_BACKENDS = {"pgsql": "pgsql", "mysql": "mysql", "sqlite": "sqlite"}
DB_NAME = "durable_workflow"
DB_USER = "workflow"
PREFIX_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,40}")
IMAGE_REF_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._/-]{0,180}(?::[A-Za-z0-9._-]{1,64})?(?:@sha256:[0-9a-f]{64})?")


def validated_prefix(value: str) -> str:
    match = PREFIX_RE.fullmatch(value)
    if not match:
        raise ValueError(f"invalid container prefix: {value!r}")
    return match.group(0)


def validated_image_ref(value: str) -> str:
    match = IMAGE_REF_RE.fullmatch(value)
    if not match:
        raise ValueError(f"invalid Docker image reference: {value!r}")
    return match.group(0)


def load_locked_images() -> dict[str, str]:
    data = json.loads(IMAGES_LOCK.read_text(encoding="utf-8"))
    images = data.get("images") or {}
    return {
        name: validated_image_ref(str(meta["ref"]))
        for name, meta in images.items()
        if isinstance(meta, dict) and meta.get("ref")
    }


def _run(
    cmd: list[str],
    *,
    check: bool = True,
    timeout: int = 600,
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    env = None
    if extra_env:
        env = dict(os.environ)
        env.update(extra_env)
    done = subprocess.run(cmd, capture_output=True, text=True, check=False, timeout=timeout, env=env)
    if check and done.returncode != 0:
        print(done.stderr[-4000:], file=sys.stderr)
        done.check_returncode()
    return done


def _docker_rm(containers: list[str], network: str | None) -> None:
    if containers:
        subprocess.run(["docker", "rm", "-f", "-v", "--", *containers], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False, timeout=60)
    if network:
        subprocess.run(["docker", "network", "rm", "--", network], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False, timeout=30)


def _keep_logs(containers: list[str]) -> None:
    """Keeps what each Server and the database wrote: an answer like
    `503 storage_unavailable` doesn't say what the database said, the log does."""
    OUTPUT_ROOT.mkdir(parents=True, exist_ok=True)
    for name in containers:
        logs = subprocess.run(["docker", "logs", "--timestamps", "--", name], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=False, timeout=60)
        # MySQL prints the root password that it made for this run.
        kept = [line for line in logs.stdout.splitlines(keepends=True) if b"PASSWORD" not in line]
        (OUTPUT_ROOT / f"{name}.log").write_bytes(b"".join(kept))


def _wait_ready(url: str, timeout_seconds: float = 90.0) -> None:
    deadline = time.monotonic() + timeout_seconds
    while time.monotonic() < deadline:
        try:
            status, _ = http_json("GET", f"{url}/api/ready", {}, None, timeout_seconds=3.0)
            if status == 200:
                return
        except Exception:  # noqa: BLE001
            pass
        time.sleep(0.5)
    raise RuntimeError(f"Server at {url} did not become ready within {timeout_seconds:.0f}s")


def _wait_db(backend: str, db_container: str, db_auth: str, timeout_seconds: float = 120.0) -> None:
    deadline = time.monotonic() + timeout_seconds
    env = dict(os.environ)
    if backend == "pgsql":
        probe = ["docker", "exec", db_container, "pg_isready", "-h", "127.0.0.1", "-U", DB_USER, "-d", DB_NAME]
    else:
        env["MYSQL_PWD"] = db_auth
        probe = [
            "docker", "exec", "-e", "MYSQL_PWD", db_container,
            "mysqladmin", "ping", "--silent", "--ssl-mode=REQUIRED", "-h", "127.0.0.1", "-u", DB_USER,
        ]
    while time.monotonic() < deadline:
        proc = subprocess.run(probe, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False, timeout=10, env=env)
        if proc.returncode == 0:
            return
        time.sleep(1.0)
    raise RuntimeError(f"Database {db_container} ({backend}) did not become ready within {timeout_seconds:.0f}s")


def _db_env_flags(backend: str, db_host: str) -> list[str]:
    if backend == "pgsql":
        return [
            "-e", "DB_CONNECTION=pgsql",
            "-e", f"DB_HOST={db_host}",
            "-e", "DB_PORT=5432",
            "-e", f"DB_DATABASE={DB_NAME}",
            "-e", f"DB_USERNAME={DB_USER}",
            "-e", "DB_PASSWORD",
        ]
    if backend == "mysql":
        return [
            "-e", "DB_CONNECTION=mysql",
            "-e", f"DB_HOST={db_host}",
            "-e", "DB_PORT=3306",
            "-e", f"DB_DATABASE={DB_NAME}",
            "-e", f"DB_USERNAME={DB_USER}",
            "-e", "DB_PASSWORD",
            "-e", "DB_SSLMODE=require",
        ]
    return []


def _start_database(backend: str, network: str, db_container: str, locked: dict[str, str], db_auth: str) -> None:
    if backend == "pgsql":
        _run(
            [
                "docker", "run", "-d", "--init", "--name", db_container, "--network", network,
                "--network-alias", "postgres",
                "-e", f"POSTGRES_DB={DB_NAME}",
                "-e", f"POSTGRES_USER={DB_USER}",
                "-e", "POSTGRES_PASSWORD",
                locked["postgres"],
                "postgres", "-c", "fsync=on", "-c", "synchronous_commit=on", "-c", "full_page_writes=on",
            ],
            extra_env={"POSTGRES_PASSWORD": db_auth},
        )
        _wait_db("pgsql", db_container, db_auth)
        return
    if backend == "mysql":
        _run(
            [
                "docker", "run", "-d", "--init", "--name", db_container, "--network", network,
                "--network-alias", "mysql",
                "-e", f"MYSQL_DATABASE={DB_NAME}",
                "-e", f"MYSQL_USER={DB_USER}",
                "-e", "MYSQL_PASSWORD",
                "-e", "MYSQL_RANDOM_ROOT_PASSWORD=yes",
                locked["mysql"],
                "--innodb-flush-log-at-trx-commit=1",
                "--sync-binlog=1",
                "--require-secure-transport=ON",
                "--log-bin-trust-function-creators=1",
            ],
            extra_env={"MYSQL_PASSWORD": db_auth},
        )
        _wait_db("mysql", db_container, db_auth)


def _bootstrap_schema(server_image: str, backend: str, network: str, db_auth: str) -> None:
    if backend == "sqlite":
        return
    host = "postgres" if backend == "pgsql" else "mysql"
    proc = _run(
        [
            "docker", "run", "--rm", "--network", network,
            "-e", "DW_RUST_EXPERIMENTAL=1",
            *_db_env_flags(backend, host),
            server_image,
            "schema-bootstrap",
        ],
        check=False,
        timeout=120,
        extra_env={"DB_PASSWORD": db_auth},
    )
    if proc.returncode != 0:
        raise RuntimeError(f"schema-bootstrap failed for {backend}: {proc.stderr or proc.stdout}")


def _build_native_image(source_dir: Path, tag: str) -> None:
    safe_tag = validated_image_ref(tag)
    _run(["docker", "build", "-f", str(source_dir / "Dockerfile.native"), "-t", safe_tag, str(source_dir)], timeout=2400)


def _start_replicas(
    server_image: str,
    backend: str,
    network: str,
    prefix: str,
    token: str,
    db_auth: str,
    replica_count: int,
) -> tuple[list[str], list[str]]:
    host = "postgres" if backend == "pgsql" else "mysql"
    containers: list[str] = []
    urls: list[str] = []
    for idx in range(replica_count):
        port = 18081 + idx
        name = f"{prefix}-{backend}-srv-{idx + 1}"
        _run(
            [
                "docker", "run", "-d", "--init", "--name", name, "--network", network,
                "-p", f"127.0.0.1:{port}:8080",
                "-e", "DW_RUST_EXPERIMENTAL=1",
                "-e", "DW_AUTH_DRIVER=token",
                "-e", "DW_AUTH_TOKEN",
                "-e", "DW_HTTP_ACCESS_LOG=false",
                # An activity handed out in an answer a killed replica never
                # sent waits for its lease; end that within the drain window.
                "-e", "DW_ACTIVITY_TASK_TIMEOUT=30",
                *_db_env_flags(backend, host),
                server_image,
            ],
            extra_env={"DW_AUTH_TOKEN": token, "DB_PASSWORD": db_auth},
        )
        containers.append(name)
        urls.append(f"http://127.0.0.1:{port}")
    for url in urls:
        _wait_ready(url)
    return containers, urls


def run_backend_soak(
    *,
    backend: str,
    server_image: str,
    locked: dict[str, str],
    duration_seconds: float,
    drain_seconds: float,
    concurrency: int,
    restart_interval: float,
    max_memory_mb: float,
    seed: int,
    prefix: str,
) -> dict[str, Any]:
    safe_prefix = validated_prefix(prefix)
    safe_image = validated_image_ref(server_image)
    network = f"{safe_prefix}-{backend}-net"
    db_container = f"{safe_prefix}-{backend}-db"
    created: list[str] = []
    replica_count = 1 if backend == "sqlite" else 2
    token = secrets.token_hex(24)
    db_auth = secrets.token_hex(16)

    _docker_rm([db_container, f"{safe_prefix}-{backend}-srv-1", f"{safe_prefix}-{backend}-srv-2"], network)
    _run(["docker", "network", "create", network])
    try:
        if backend in ("pgsql", "mysql"):
            created.append(db_container)
            _start_database(backend, network, db_container, locked, db_auth)
            _bootstrap_schema(safe_image, backend, network, db_auth)

        replicas, urls = _start_replicas(safe_image, backend, network, safe_prefix, token, db_auth, replica_count)
        created.extend(replicas)

        cmd = [
            sys.executable,
            str(SOAK_SCRIPT),
            "--base-urls", ",".join(urls),
            "--token", token,
            "--queue", f"soak-{backend}",
            "--duration-seconds", str(duration_seconds),
            "--drain-seconds", str(drain_seconds),
            "--concurrency", str(concurrency),
            "--chaos-worker-churn", "4.0",
            "--chaos-duplicate-rate", "0.25",
            "--chaos-restart-containers", ",".join(replicas),
            "--chaos-restart-interval", str(restart_interval),
            "--max-server-memory-mb", str(max_memory_mb),
            "--trace-name", f"{backend}-soak.trace",
            "--seed", str(seed),
        ]
        proc = subprocess.run(cmd, capture_output=True, text=True, check=False, timeout=int(duration_seconds + drain_seconds + 240))
        stdout = (proc.stdout or "").strip()
        if not stdout:
            raise RuntimeError(f"soak_chaos.py produced no output (rc={proc.returncode}): {proc.stderr}")
        report = json.loads(stdout)
        report["backend"] = backend
        report["exit_code"] = proc.returncode
        return report
    finally:
        try:
            _keep_logs(created)
        finally:
            _docker_rm(created, network)


def _format_backend_row(res: dict[str, Any]) -> str:
    chaos = res.get("chaos") or {}
    peaks = res.get("peak_server_memory_mb") or {}
    peak_val = f"{max(peaks.values()):.1f}" if peaks else "n/a"
    answers = res.get("answer_seconds") or {}
    lat = " | ".join(
        f"{times['p50']:.2f} / {times['p99']:.2f}" if times.get("p50") is not None else "n/a"
        for times in (answers.get("poll") or {}, answers.get("completion") or {})
    )
    verdict = "PASS" if res.get("passed") else "FAIL"
    return (
        f"| {res.get('backend')} | {res.get('replicas', 1)} | {verdict} | "
        f"{res.get('workflows_started', 0)} / {res.get('workflows_completed', 0)} | "
        f"{res.get('audited_runs', 0)} | {lat} | {peak_val} | "
        f"{chaos.get('server_restarts', 0)} | {chaos.get('worker_rotations', 0)} | "
        f"{chaos.get('duplicate_probes', 0)} / {chaos.get('conflict_probes', 0)} | "
        f"{res.get('violation_count', 0)} |"
    )


def format_markdown_summary(results: list[dict[str, Any]], meta: dict[str, Any]) -> str:
    lines = [
        "## Multi-Replica Chaos Soak Summary",
        "",
        f"- **Server ref / image:** `{meta.get('server_target')}`",
        f"- **Plan / Region:** `{meta.get('plan')}` / `{meta.get('region')}`",
        f"- **Duration per backend:** `{meta.get('duration_seconds')}s` (drain `{meta.get('drain_seconds')}s`, concurrency `{meta.get('concurrency')}`)",
        "",
        "| Backend | Replicas | Passed | Started / Completed | Audited Runs | Poll p50 / p99 (s) | Completion p50 / p99 (s) | Peak Mem (MiB) | Restarts | Rotations | Dup / Conflict Probes | Violations |",
        "| --- | ---: | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
        *(_format_backend_row(res) for res in results),
    ]
    for res in results:
        violations = res.get("violations") or []
        if violations:
            lines.extend(["", f"### Violations ({res.get('backend')})", ""])
            lines.extend(f"- {item}" for item in violations[:25])
    return "\n".join(lines) + "\n"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Multi-replica Vultr chaos soak runner")
    parser.add_argument("--backends", default="pgsql,mysql")
    parser.add_argument("--duration-seconds", type=float, default=180.0)
    parser.add_argument("--drain-seconds", type=float, default=90.0)
    parser.add_argument("--concurrency", type=int, default=4)
    parser.add_argument("--restart-interval", type=float, default=35.0)
    parser.add_argument("--max-server-memory-mb", type=float, default=256.0)
    parser.add_argument("--seed", type=int, default=1858)
    parser.add_argument("--server-image", default="")
    parser.add_argument("--build-source", action="store_true", help="Build Dockerfile.native from the repo checkout")
    parser.add_argument("--plan", default="local")
    parser.add_argument("--region", default="local")
    parser.add_argument("--server-ref", default="HEAD")
    parser.add_argument("--prefix", type=validated_prefix, default="dw-soak")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    raw_backends = [b.strip() for b in args.backends.split(",") if b.strip()]
    if not raw_backends or any(b not in VALID_BACKENDS for b in raw_backends):
        print(f"invalid backends: {raw_backends} (valid: {tuple(VALID_BACKENDS)})", file=sys.stderr)
        return 2
    backends = [VALID_BACKENDS[b] for b in raw_backends]

    locked = load_locked_images()
    # First, because the Server's build takes longer than everything else before the soak.
    databases = [locked[name] for backend, name in (("pgsql", "postgres"), ("mysql", "mysql")) if backend in backends]
    subprocess.run(["bash", str(ROOT / "scripts" / "ci" / "pull-images.sh"), *databases], check=True, stdout=sys.stderr)
    safe_prefix = validated_prefix(args.prefix)
    raw_image = args.server_image.strip()
    if args.build_source or not raw_image:
        server_image = validated_image_ref(f"{safe_prefix}-native:sut")
        _build_native_image(ROOT, server_image)
    else:
        server_image = validated_image_ref(raw_image)

    OUTPUT_ROOT.mkdir(parents=True, exist_ok=True)
    results: list[dict[str, Any]] = []
    for idx, backend in enumerate(backends):
        report = run_backend_soak(
            backend=backend,
            server_image=server_image,
            locked=locked,
            duration_seconds=args.duration_seconds,
            drain_seconds=args.drain_seconds,
            concurrency=args.concurrency,
            restart_interval=args.restart_interval,
            max_memory_mb=args.max_server_memory_mb,
            seed=args.seed + idx * 1000,
            prefix=args.prefix,
        )
        (OUTPUT_ROOT / f"{backend}.json").write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        results.append(report)

    meta = {
        "server_target": args.server_image.strip() or args.server_ref,
        "plan": args.plan,
        "region": args.region,
        "duration_seconds": args.duration_seconds,
        "drain_seconds": args.drain_seconds,
        "concurrency": args.concurrency,
    }
    summary = {"passed": all(r.get("passed") for r in results), "meta": meta, "results": results}
    (OUTPUT_ROOT / "summary.json").write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    md = format_markdown_summary(results, meta)
    (OUTPUT_ROOT / "summary.md").write_text(md, encoding="utf-8")
    print(md)
    return 0 if summary["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
