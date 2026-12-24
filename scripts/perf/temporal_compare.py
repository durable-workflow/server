#!/usr/bin/env python3
"""Temporal comparison race (Server #1081).

Races the native Server on SQLite, MySQL 8.0 and PostgreSQL 16 against
Temporal's server with the same workflow and activity code, worker count,
race size and repetitions. The target host runs only the system under test
and its database; the driver host runs the workers and the load generator,
and every start and close time is taken on the driver's clock.

Subcommands:

  check      verify image pins, Dockerfile bases and Compose durability
             without starting anything
  run        build the images, run every race on the target and driver Docker
             hosts, and write summary.json and summary.md
  race       (inside the load generator container) start one batch of
             workflows and report when each one closed
  summarize  rebuild summary.json and summary.md from a run's rep files

`run` and `check` use only the standard library, so they run with the host's
python3. `race` needs the locked `temporalio` client and runs under uv in the
load generator image (benchmarks/temporal-compare/loadgen/Dockerfile).
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import shlex
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from uuid import uuid4
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))

from perf_common import (  # noqa: E402  (sibling module, stdlib only)
    auth_headers,
    command_output,
    file_sha256,
    github_actions_provenance_present,
    http_json,
    percentile,
    run_provenance,
)

REPO_ROOT = Path(__file__).resolve().parents[2]
HARNESS = REPO_ROOT / "benchmarks" / "temporal-compare"
IMAGES_LOCK = HARNESS / "images.lock.json"
TARGET_COMPOSE = HARNESS / "target.compose.yml"
DRIVER_COMPOSE = HARNESS / "driver.compose.yml"
LOCAL_TARGET_COMPOSE = HARNESS / "local-target.compose.yml"
LOCAL_DRIVER_COMPOSE = HARNESS / "local-driver.compose.yml"
GROUP_COMMIT_COMPOSE = HARNESS / "group-commit-target.compose.yml"
GROUP_COMMIT_ORDER = ("baseline", "batch", "batch", "baseline")
INSTANCE_TRANSITIONS_COMPOSE = HARNESS / "instance-transitions-target.compose.yml"
INSTANCE_TRANSITIONS_ORDER = ("baseline", "scoped", "scoped", "baseline")
INSTANCE_IDLE_REPS = 5
INSTANCE_METRICS = ("activity_continuations_committed", "local_completions_committed")
# The environment switch each paired experiment's compose file sets on the
# target. A paired run refuses a Native source that never reads its switch:
# the unknown name is only a startup warning, so every variant slot would
# otherwise run the baseline and the run would spend its VM hours on nothing
# (Server #1683, runs 49192979354 and 49192996633).
VARIANT_SWITCHES = {
    "group-commit": ("DW_MYSQL_GROUP_COMMIT", GROUP_COMMIT_COMPOSE),
    "instance-transitions": ("DW_NATIVE_INSTANCE_TRANSITIONS", INSTANCE_TRANSITIONS_COMPOSE),
}
# Native's crate root moved from rust/src to src; either layout is searched.
VARIANT_SOURCE_ROOTS = ("src", "rust/src")
# Published PHP worker for negotiated v2 and local activities (first qualified
# in #1435 at 3.38.0). A Server refuses workers with an SDK that is too old, and
# SDK 3.70.0 refuses a Server before 3.77. So both race workers use 3.70.0, and
# a paired run can only compare sources from 3.77 on.
INSTANCE_PHP_WORKER_PIN = ("3.70.0", "c745ec37d219168f8385717b91b1f48c635f622a")
# The paired build uses the shared remote, local and long-steps workflow
# entrypoint (long-steps since Server #1683).
INSTANCE_PHP_WORKER_ENTRYPOINT_SHA256 = "bd8684a1a177d95f0cadd49752956cbfbaa29191815162d4d2639daac9981e41"


def variant_switch_readers(source: Path, name: str) -> list[str]:
    """Rust files under the source's crate root that read `name` from the environment."""
    read = re.compile(r"(?:env::var(?:_os)?|settings::flag)\(\s*\"" + re.escape(name) + r"\"\s*[,)]")
    readers = []
    for root in VARIANT_SOURCE_ROOTS:
        directory = source / root
        if not directory.is_dir():
            continue
        for path in sorted(directory.rglob("*.rs")):
            if path.is_file() and read.search(path.read_text(encoding="utf-8", errors="replace")):
                readers.append(path.relative_to(source).as_posix())
    return readers


def variant_switch_errors(source: Path, experiment: str) -> list[str]:
    """Refusals for a paired experiment whose Native source cannot select its variant."""
    name, _ = VARIANT_SWITCHES[experiment]
    if not any((source / root).is_dir() for root in VARIANT_SOURCE_ROOTS):
        return [f"{source} has no Native crate source ({' or '.join(VARIANT_SOURCE_ROOTS)})"]
    if not variant_switch_readers(source, name):
        return [f"the Native source never reads {name}, so every {experiment} variant slot would run the baseline; "
                "dispatch the experiment branch's exact SHA as server_ref"]
    return []


class InstanceTransitionPreflightError(RuntimeError):
    """A scoped workload cannot exercise the path it is intended to measure."""


# The same pinned Python image used by the Native release smoke check.
GROUP_METRICS_IMAGE = "mirror.gcr.io/library/python@sha256:bf44cdfcb76cd3b41e879bc058fc37ec5872002ccfde7fcb765e218cde0cd79c"
COMPOSER_LOCK = "composer.lock"

RACES = {
    "five-steps": "race.five_steps",
    "five-local-steps": "race.five_local_steps",
    "long-steps": "race.long_steps",
}
# The Temporal comparison and the paired experiments race these by default.
DEFAULT_RACES = ("five-steps", "five-local-steps")
# Server #1683: 100 sequential activities per workflow, so each run's history
# grows to several hundred events. Only Native source A/B/B/A comparisons run
# it (Temporal's workers have no such workflow), with its own fixed workload.
LONG_STEPS = "long-steps"
LONG_STEPS_WORKLOAD = {"workflows": 20, "warmup_workflows": 2, "rep_timeout": 900}


def race_workload(race: str, config: dict[str, Any], rep_timeout: int) -> tuple[int, int, int]:
    """Workflows per rep, warmup workflows and rep timeout for one race."""
    if race == LONG_STEPS:
        return (LONG_STEPS_WORKLOAD["workflows"], LONG_STEPS_WORKLOAD["warmup_workflows"],
                LONG_STEPS_WORKLOAD["rep_timeout"])
    return config["workflows"], config["warmup_workflows"], rep_timeout
BACKENDS = ("sqlite", "mysql", "pgsql")
TEMPORAL = "temporal"
NATIVE_TOKEN = "race-token"
# Each system starts this many workflows at once, through the same bounded
# pool on both sides.
DEFAULT_START_CONCURRENCY = 16
# Each side observes a workflow's close through a per-workflow long poll:
# Temporal's client waits on its close-event history long poll, and the load
# generator waits on the native run's history long poll (`wait_new_event=1`)
# until the run's terminal event. The native Server answers that poll only
# after the history commit, so it can only delay a native close. (Until Server
# #1683 the native side listed running workflows every 50 ms, and that list
# was a large share of the target database's statement CPU.)
NATIVE_CLOSE_OBSERVATION = "history long poll (wait_new_event) per workflow"
# The native Server holds a history long poll for DW_WORKER_POLL_TIMEOUT
# (30 s by default) before answering an empty page.
NATIVE_HISTORY_POLL_SECONDS = 75
NATIVE_TERMINAL_EVENTS = {
    "WorkflowCompleted": "completed",
    "WorkflowFailed": "failed",
    "WorkflowCancelled": "cancelled",
    "WorkflowTerminated": "terminated",
    "WorkflowTimedOut": "timed_out",
    "WorkflowContinuedAsNew": "continued_as_new",
}
# Provisional until calibration (#1081 stage 2) sets the drift threshold from
# two weeks of runs.
DEFAULT_DRIFT_THRESHOLD = 0.10
DEFAULT_IDLE_CPU_THRESHOLD = 0.10
DEFAULT_IDLE_WAIT_SECONDS = 75
IDLE_CLEANUP_SECONDS = 3
GUEST_PROCESS_SNAPSHOT = r"""
snapshot() {
    for stat_file in /proc/[0-9]*/stat; do
        if IFS= read -r stat_line < "$stat_file"; then
            printf '%s\n' "$stat_line"
        fi
    done 2>/dev/null | LC_ALL=C tr -cd '\11\12\40-\176'
}
"""
DIGEST_REF = re.compile(r"^[a-z0-9][a-z0-9._/:-]*@sha256:[0-9a-f]{64}$")
FROM_LINE = re.compile(r"^\s*FROM\s+(?:--platform=\S+\s+)?(?P<ref>\S+)(?:\s+AS\s+(?P<alias>\S+))?\s*$", re.IGNORECASE)
HARNESS_DOCKERFILES = (
    "Dockerfile.native",
    "benchmarks/temporal-compare/workers/sdk-php/Dockerfile",
    "benchmarks/temporal-compare/workers/roadrunner/Dockerfile",
    "benchmarks/temporal-compare/loadgen/Dockerfile",
)
# Settings that weaken commit durability. Every database keeps its default
# (fsync on commit); the harness refuses a configuration that names any of
# these in a command, entrypoint or environment value.
NON_DEFAULT_DURABILITY = (
    re.compile(r"synchronous\s*[=(]\s*['\"]?(off|0|normal|1)\b", re.IGNORECASE),
    re.compile(r"innodb[-_]flush[-_]log[-_]at[-_]trx[-_]commit\s*=\s*[02]\b", re.IGNORECASE),
    re.compile(r"sync[-_]binlog\s*=\s*0\b", re.IGNORECASE),
    re.compile(r"\bfsync\s*=\s*(off|false|0)\b", re.IGNORECASE),
    re.compile(r"synchronous_commit\s*=\s*(off|local)\b", re.IGNORECASE),
    re.compile(r"full_page_writes\s*=\s*(off|false|0)\b", re.IGNORECASE),
    re.compile(r"journal_mode\s*[=(]\s*['\"]?(off|memory)\b", re.IGNORECASE),
    re.compile(r"--sqlite-pragma\b", re.IGNORECASE),
    re.compile(r"\bmode\s*=\s*memory\b", re.IGNORECASE),
    re.compile(r"skip[-_]log[-_]bin|disable[-_]log[-_]bin", re.IGNORECASE),
)


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def log(message: str) -> None:
    print(f"[temporal-compare] {utc_now()} {message}", file=sys.stderr, flush=True)


# ---------------------------------------------------------------------------
# Pins and durability (checked before anything starts)


def load_images_lock(path: Path = IMAGES_LOCK) -> dict[str, dict[str, str]]:
    lock = json.loads(path.read_text())
    images = lock.get("images")
    if not isinstance(images, dict) or not images:
        raise ValueError(f"{path} must map image names to pinned references")
    for name, entry in images.items():
        ref = entry.get("ref", "") if isinstance(entry, dict) else ""
        if not DIGEST_REF.match(ref):
            raise ValueError(f"{path}: image {name} is not pinned by sha256 digest: {ref!r}")
    return images


def locked_digests(images: dict[str, dict[str, str]]) -> set[str]:
    return {entry["ref"].rsplit("@", 1)[1] for entry in images.values()}


def dockerfile_pin_errors(path: Path, images: dict[str, dict[str, str]]) -> list[str]:
    """Every FROM is a digest the lock names, or an earlier stage of the same file."""
    errors = []
    stages: set[str] = set()
    digests = locked_digests(images)
    for number, line in enumerate(path.read_text().splitlines(), start=1):
        match = FROM_LINE.match(line)
        if not match:
            continue
        ref = match.group("ref")
        if ref in stages:
            pass
        elif not DIGEST_REF.match(ref):
            errors.append(f"{path.name}:{number}: base image {ref} is not pinned by digest")
        elif ref.rsplit("@", 1)[1] not in digests:
            errors.append(f"{path.name}:{number}: base image {ref} is not in images.lock.json")
        if match.group("alias"):
            stages.add(match.group("alias"))
    return errors


def compose_image_errors(config: dict[str, Any], images: dict[str, dict[str, str]], built: set[str]) -> list[str]:
    """Each service runs a locked image or an image this harness just built."""
    errors = []
    refs = {entry["ref"] for entry in images.values()}
    for name, service in sorted((config.get("services") or {}).items()):
        image = str(service.get("image", ""))
        if image in refs or image in built:
            continue
        errors.append(f"service {name} image {image or '(none)'} is neither locked nor built by the harness")
    return errors


def _strings(value: Any) -> list[str]:
    if value is None:
        return []
    if isinstance(value, str):
        return [value]
    if isinstance(value, dict):
        return [f"{key}={item}" for key, item in value.items()]
    if isinstance(value, list):
        return [str(item) for item in value]
    return [str(value)]


def durability_errors(config: dict[str, Any], profile: str) -> list[str]:
    """Refuse non-default durability, in-memory databases and plaintext MySQL."""
    errors = []
    services = config.get("services") or {}
    for name, service in sorted(services.items()):
        values = _strings(service.get("command")) + _strings(service.get("entrypoint")) + _strings(service.get("environment"))
        for value in values:
            for pattern in NON_DEFAULT_DURABILITY:
                if pattern.search(value):
                    errors.append(f"service {name} sets non-default durability: {value}")
        if service.get("tmpfs"):
            errors.append(f"service {name} mounts tmpfs; databases must live on disk")
        for volume in service.get("volumes") or []:
            if isinstance(volume, dict) and volume.get("type") == "tmpfs":
                errors.append(f"service {name} mounts tmpfs; databases must live on disk")
    if profile == "native-mysql":
        mysql = services.get("mysql", {})
        native = services.get("native-mysql", {})
        if "--require-secure-transport=ON" not in _strings(mysql.get("command")):
            errors.append("mysql must refuse connections without TLS (--require-secure-transport=ON)")
        if str((native.get("environment") or {}).get("DB_SSLMODE", "")).lower() not in ("require", "required"):
            errors.append("native-mysql must connect with DB_SSLMODE=require")
    for name, service in services.items():
        if name in ("mysql", "postgres", "temporal", "native-sqlite"):
            if not any(isinstance(v, dict) and v.get("type") == "volume" for v in service.get("volumes") or []):
                errors.append(f"service {name} must keep its database on a named volume")
    return errors


def mysql_durability_errors(row: str) -> list[str]:
    """Runtime check of `SELECT @@innodb_flush_log_at_trx_commit, @@sync_binlog, @@require_secure_transport`."""
    fields = row.split()
    if len(fields) != 3:
        return [f"unexpected MySQL durability answer: {row!r}"]
    expected = ("1", "1", "1")
    names = ("innodb_flush_log_at_trx_commit", "sync_binlog", "require_secure_transport")
    return [f"MySQL {name} is {value}, expected {want}" for name, value, want in zip(names, fields, expected) if value != want]


def postgres_durability_errors(row: str) -> list[str]:
    """Runtime check of fsync, synchronous_commit and full_page_writes."""
    fields = row.split("|")
    if len(fields) != 3:
        return [f"unexpected PostgreSQL durability answer: {row!r}"]
    names = ("fsync", "synchronous_commit", "full_page_writes")
    return [f"PostgreSQL {name} is {value.strip()}, expected on" for name, value in zip(names, fields) if value.strip() != "on"]


def busy_host_errors(preflight: dict[str, Any], threshold: float) -> list[str]:
    errors = []
    if preflight.get("error"):
        errors.append(f"{preflight.get('role')} host {preflight['error']}")
    elif preflight.get("cpu_busy_fraction") is None:
        errors.append(f"{preflight.get('role')} host idle check did not measure CPU")
    elif preflight["cpu_busy_fraction"] > threshold:
        errors.append(
            f"{preflight.get('role')} host is busy: {preflight['cpu_busy_fraction']:.1%} CPU over the idle window (limit {threshold:.0%})"
        )
    if preflight.get("running_containers", 0):
        errors.append(f"{preflight.get('role')} host runs {preflight['running_containers']} other containers")
    return errors


def system_order(backends: list[str]) -> list[str]:
    """Temporal, every native backend in order, then Temporal again for drift."""
    return [TEMPORAL, *[f"native-{backend}" for backend in BACKENDS if backend in backends], TEMPORAL]


# ---------------------------------------------------------------------------
# Results


def stats(values: list[float]) -> dict[str, float | None]:
    if not values:
        return {"count": 0, "min": None, "p50": None, "p95": None, "max": None, "mean": None}
    return {
        "count": len(values),
        "min": round(min(values), 6),
        "p50": percentile(values, 0.50),
        "p95": percentile(values, 0.95),
        "max": round(max(values), 6),
        "mean": round(statistics.fmean(values), 6),
    }


def system_summary(reps: list[dict[str, Any]]) -> dict[str, Any]:
    clean = [rep for rep in reps if rep.get("ok")]
    race = [float(rep["race_seconds"]) for rep in clean]
    median = round(statistics.median(race), 6) if race else None
    return {
        "reps": len(reps),
        "clean_reps": len(clean),
        "median_race_seconds": median,
        "min_race_seconds": round(min(race), 6) if race else None,
        "max_race_seconds": round(max(race), 6) if race else None,
        "spread_fraction": round((max(race) - min(race)) / median, 6) if race and median else None,
        "median_p50_workflow_seconds": round(statistics.median([rep["workflow_seconds"]["p50"] for rep in clean]), 6) if clean else None,
        "median_p95_workflow_seconds": round(statistics.median([rep["workflow_seconds"]["p95"] for rep in clean]), 6) if clean else None,
        "target_cpu": cpu_summary([rep.get("target_cpu") for rep in clean]),
    }


def race_headline(slots: list[dict[str, Any]], drift_threshold: float) -> dict[str, Any]:
    """The slowest native backend against Temporal, for one race.

    SQLite is never the headline on its own: the headline needs all three
    backends, and it is the slowest of them. Two Temporal results that differ
    by more than the drift threshold make the race unusable.
    """
    reasons = []
    temporal = [slot["summary"]["median_race_seconds"] for slot in slots if slot["system"] == TEMPORAL]
    native = {slot["system"].removeprefix("native-"): slot["summary"]["median_race_seconds"] for slot in slots if slot["system"] != TEMPORAL}
    for slot in slots:
        if slot["summary"]["clean_reps"] != slot["summary"]["reps"] or slot["summary"]["reps"] == 0:
            reasons.append(f"{slot['system']} (slot {slot['slot']}) has failed reps")
    drift = None
    if len(temporal) == 2 and None not in temporal:
        drift = round(abs(temporal[1] - temporal[0]) / temporal[0], 6)
        if drift > drift_threshold:
            reasons.append(f"Temporal drifted {drift:.1%} between its two runs (limit {drift_threshold:.0%})")
    else:
        reasons.append("Temporal did not complete both of its runs")
    missing = [backend for backend in BACKENDS if native.get(backend) is None]
    if missing:
        reasons.append("the headline needs SQLite, MySQL and PostgreSQL; missing " + ", ".join(missing))
    reference = round(statistics.fmean(temporal), 6) if len(temporal) == 2 and None not in temporal else None
    slowest = None
    ratio = None
    if not missing and reference:
        slowest = max(BACKENDS, key=lambda backend: native[backend])
        ratio = round(native[slowest] / reference, 4)
    return {
        "usable": not reasons,
        "reasons": reasons,
        "temporal_runs_seconds": temporal,
        "temporal_reference_seconds": reference,
        "temporal_drift_fraction": drift,
        "drift_threshold_fraction": drift_threshold,
        "native_seconds": native,
        "slowest_native_backend": slowest,
        "slowest_native_seconds": native.get(slowest) if slowest else None,
        "ratio_slowest_native_to_temporal": ratio,
    }


def build_summary(config: dict[str, Any], provenance: dict[str, Any], slots: list[dict[str, Any]], failures: list[str]) -> dict[str, Any]:
    races = {}
    for race in config["races"]:
        race_slots = [slot for slot in slots if slot["race"] == race]
        for slot in race_slots:
            slot["summary"] = system_summary(slot["reps"])
        races[race] = {
            "workflow_type": RACES[race],
            "slots": race_slots,
            "headline": race_headline(race_slots, config["drift_threshold"]),
        }
    usable = not failures and all(race["headline"]["usable"] for race in races.values())
    publishable = usable and not config["local_stand_in"] and config["idle_preflight_enforced"]
    return {
        "schema": "durable-workflow.temporal-compare.summary.v1",
        "generated_at": utc_now(),
        "usable": usable,
        "publishable": publishable,
        "failures": failures,
        "config": config,
        "provenance": provenance,
        "races": races,
    }


def valid_group_counts(counts: Any) -> bool:
    return (isinstance(counts, list) and len(counts) == 4
            and all(type(count) is int and count >= 0 for count in counts))


def grouping_evidence_present(arm: dict[str, Any]) -> bool:
    # Group commit joins workflow-task completions (local-activity markers
    # included) as well as v2 continuations, so both races must group.
    if arm["variant"] != "batch":
        return True
    counts = arm.get("commits_by_members_1_to_4")
    return valid_group_counts(counts) and any(counts[1:])


def summarize_group_commit_race(arms: list[dict[str, Any]], race: str,
                                config: dict[str, Any]) -> dict[str, Any]:
    reasons = []
    if tuple(arm["variant"] for arm in arms) != GROUP_COMMIT_ORDER:
        reasons.append("the four A/B/B/A slots are required")
    for arm in arms:
        arm["summary"] = system_summary(arm["reps"])
        if arm["summary"]["clean_reps"] != config["reps"]:
            reasons.append(f"slot {arm['slot']} did not complete every repetition")
        if not grouping_evidence_present(arm):
            reasons.append(f"slot {arm['slot']} lacks grouped commit evidence")
    variants = {}
    for variant in ("baseline", "batch"):
        medians = [arm["summary"]["median_race_seconds"] for arm in arms if arm["variant"] == variant]
        if len(medians) != 2 or any(median is None or median <= 0 for median in medians):
            continue
        if abs(medians[1] - medians[0]) / medians[0] > config["drift_threshold"]:
            reasons.append(f"{variant} exceeded the drift threshold")
        variants[variant] = round(statistics.fmean(medians), 6)
    if len(variants) != 2:
        reasons.append("both variants need two positive race medians")
    ratio = None if reasons else round(variants["batch"] / variants["baseline"], 4)
    return {"slots": arms, "median_seconds": variants, "batch_to_baseline": ratio, "reasons": reasons}


def group_commit_summary(config: dict[str, Any], provenance: dict[str, Any],
                         slots: list[dict[str, Any]], failures: list[str]) -> dict[str, Any]:
    races = {}
    for race in config["races"]:
        arms = sorted((slot for slot in slots if slot["race"] == race), key=lambda arm: arm["slot"])
        races[race] = summarize_group_commit_race(arms, race, config)
    return {
        "schema": "durable-workflow.native-group-commit.summary.v1",
        "generated_at": utc_now(),
        "usable": not failures and all(not race["reasons"] for race in races.values()),
        "publishable": False,
        "config": config,
        "provenance": provenance,
        "races": races,
        "failures": failures,
    }


def render_group_commit_summary(summary: dict[str, Any]) -> str:
    provenance = summary["provenance"]
    lines = [
        "## Native MySQL commit batching A/B/B/A",
        "",
        f"Native source `{provenance.get('native_source_sha', 'unknown')}`.",
        f"PHP SDK `{provenance.get('sdks', {}).get('durable-workflow/sdk', 'unknown')}`.",
        "",
        "| Workload | Baseline seconds | Batch seconds | Batch / baseline |",
        "| --- | ---: | ---: | ---: |",
    ]
    for name, race in summary["races"].items():
        times = race["median_seconds"]
        lines.append(f"| {name} | {_fmt(times.get('baseline'))} | {_fmt(times.get('batch'))} | {_fmt(race['batch_to_baseline'])} |")
    failures = summary["failures"] + [f"{name}: {reason}" for name, race in summary["races"].items() for reason in race["reasons"]]
    if failures:
        lines += ["", *(f"- {failure}" for failure in failures)]
    return "\n".join(lines) + "\n"


def summarize_instance_race(arms: list[dict[str, Any]], race: str,
                            config: dict[str, Any]) -> dict[str, Any]:
    reasons = []
    if tuple(arm["variant"] for arm in arms) != INSTANCE_TRANSITIONS_ORDER:
        reasons.append("the four A/B/B/A slots are required")
    field = INSTANCE_METRICS[0 if race == "five-steps" else 1]
    expected = config["workflows"] * config["reps"] * (5 if race == "five-steps" else 1)
    minimum = (expected * 4 + 4) // 5
    for arm in arms:
        arm["summary"] = system_summary(arm["reps"])
        if arm["summary"]["clean_reps"] != config["reps"]:
            reasons.append(f"slot {arm['slot']} did not complete every repetition")
        if len(arm.get("idle_samples", [])) != INSTANCE_IDLE_REPS:
            reasons.append(f"slot {arm['slot']} lacks the idle controls")
        if arm["variant"] == "scoped":
            count = arm.get("instance_transition_commits", {}).get(field)
            if type(count) is not int or not minimum <= count <= expected:
                reasons.append(f"slot {arm['slot']} lacks scoped commit coverage ({minimum}/{expected} required)")

    variants = {}
    for variant in ("baseline", "scoped"):
        selected = [arm for arm in arms if arm["variant"] == variant]
        medians = [arm["summary"]["median_race_seconds"] for arm in selected]
        if len(medians) != 2 or any(median is None or median <= 0 for median in medians):
            continue
        if abs(medians[1] - medians[0]) / medians[0] > config["drift_threshold"]:
            reasons.append(f"{variant} exceeded the drift threshold")
        variants[variant] = {
            "median_seconds": round(statistics.fmean(medians), 6),
            "p95_seconds": round(statistics.fmean(arm["summary"]["median_p95_workflow_seconds"] for arm in selected), 6),
            "idle_p95_seconds": percentile([value for arm in selected for value in arm.get("idle_samples", [])], 0.95)
                if all(len(arm.get("idle_samples", [])) == INSTANCE_IDLE_REPS for arm in selected) else None,
        }
    if len(variants) != 2:
        reasons.append("both variants need two positive race medians")
    ratios = {}
    if not reasons:
        for name in ("median_seconds", "p95_seconds", "idle_p95_seconds"):
            baseline = variants["baseline"][name]
            scoped = variants["scoped"][name]
            if not baseline or not scoped:
                reasons.append(f"missing positive {name} evidence")
            else:
                ratios[name] = scoped / baseline
    qualified = not reasons and (ratios["median_seconds"] <= 0.80 and ratios["p95_seconds"] <= 1.05
                                 and ratios["idle_p95_seconds"] <= 1.05)
    return {"slots": arms, "variants": variants,
            "ratios_scoped_to_baseline": {name: round(ratio, 4) for name, ratio in ratios.items()},
            "passes_performance_target": qualified, "reasons": reasons}


def instance_transition_summary(config: dict[str, Any], provenance: dict[str, Any],
                                slots: list[dict[str, Any]], failures: list[str]) -> dict[str, Any]:
    races = {race: summarize_instance_race(sorted((slot for slot in slots if slot["race"] == race),
                                                   key=lambda arm: arm["slot"]), race, config) for race in config["races"]}
    usable = not failures and all(not race["reasons"] for race in races.values())
    return {"schema": "durable-workflow.native-instance-transitions.summary.v1", "generated_at": utc_now(),
            "usable": usable, "publishable": False,
            "passes_performance_target": usable and all(race["passes_performance_target"] for race in races.values()),
            "config": config, "provenance": provenance, "races": races, "failures": failures}


def render_instance_transition_summary(summary: dict[str, Any]) -> str:
    source = summary["provenance"].get("native_source_sha", "unknown")
    verdict = "passes" if summary["passes_performance_target"] else "has not established the performance target"
    lines = ["## Native MySQL instance-scoped transitions A/B/B/A", "",
             f"Native source `{source}` {verdict} for {', '.join(summary['races'])}.", "",
             "| Workload | Baseline wall s | Scoped wall s | Wall ratio | p95 ratio | Idle p95 ratio |",
             "| --- | ---: | ---: | ---: | ---: | ---: |"]
    for name, race in summary["races"].items():
        variants = race["variants"]
        ratios = race["ratios_scoped_to_baseline"]
        lines.append(f"| {name} | {_fmt(variants.get('baseline', {}).get('median_seconds'))} | "
                     f"{_fmt(variants.get('scoped', {}).get('median_seconds'))} | {_fmt(ratios.get('median_seconds'))} | "
                     f"{_fmt(ratios.get('p95_seconds'))} | {_fmt(ratios.get('idle_p95_seconds'))} |")
    failures = summary["failures"] + [f"{name}: {reason}" for name, race in summary["races"].items() for reason in race["reasons"]]
    if failures:
        lines += ["", *(f"- {failure}" for failure in failures)]
    return "\n".join(lines) + "\n"


SOURCE_ORDER = ("baseline", "candidate", "candidate", "baseline")


def source_comparison_summary(config: dict[str, Any], provenance: dict[str, Any],
                              slots: list[dict[str, Any]], failures: list[str]) -> dict[str, Any]:
    races = {}
    for race in config["races"]:
        arms = sorted((arm for arm in slots if arm["race"] == race), key=lambda arm: arm["slot"])
        reasons = [] if tuple(arm["variant"] for arm in arms) == SOURCE_ORDER else ["four A/B/B/A slots are required"]
        for arm in arms:
            arm["summary"] = system_summary(arm["reps"])
            if arm["summary"]["clean_reps"] != config["reps"]:
                reasons.append(f"slot {arm['slot']} did not complete every repetition")
            expected = provenance.get("source_images", {}).get(arm["variant"], {})
            image_id = expected.get("id")
            if not image_id or arm.get("observed_image_id") != image_id or arm.get("native_source_sha") != expected.get("sha"):
                reasons.append(f"slot {arm['slot']} lacks exact source and image evidence")
        variants = {}
        for variant in ("baseline", "candidate"):
            results = [arm["summary"] for arm in arms if arm["variant"] == variant]
            medians = [result["median_race_seconds"] for result in results]
            p95 = [result["median_p95_workflow_seconds"] for result in results]
            if len(results) != 2 or any(value is None or value <= 0 for value in medians + p95):
                reasons.append(f"{variant} lacks two positive wall-time and p95 results")
                continue
            if abs(medians[1] - medians[0]) / medians[0] > config["drift_threshold"]:
                reasons.append(f"{variant} exceeded the drift threshold")
            variants[variant] = {"wall_seconds": statistics.fmean(medians), "p95_seconds": statistics.fmean(p95)}
        ratios = {} if reasons else {key: round(variants["candidate"][key] / variants["baseline"][key], 4)
                                     for key in ("wall_seconds", "p95_seconds")}
        races[race] = {"slots": arms, "variants": variants, "candidate_to_baseline": ratios, "reasons": reasons}
    return {"schema": "durable-workflow.native-source-comparison.summary.v1",
            "generated_at": utc_now(), "usable": not failures and all(not race["reasons"] for race in races.values()),
            "publishable": False, "config": config, "provenance": provenance, "races": races, "failures": failures}


def render_source_comparison(summary: dict[str, Any]) -> str:
    images = summary["provenance"].get("source_images", {})
    lines = ["## Native MySQL source revisions A/B/B/A", "",
             f"Baseline `{images.get('baseline', {}).get('sha', 'unknown')}`.",
             f"Candidate `{images.get('candidate', {}).get('sha', 'unknown')}`.", "",
             "| Workload | Baseline wall s | Candidate wall s | Wall ratio | p95 ratio |",
             "| --- | ---: | ---: | ---: | ---: |"]
    for label, race in summary["races"].items():
        variants, ratios = race["variants"], race["candidate_to_baseline"]
        baseline = variants.get("baseline", {}).get("wall_seconds")
        candidate = variants.get("candidate", {}).get("wall_seconds")
        lines.append(f"| {label} | {_fmt(baseline)} | {_fmt(candidate)} | "
                     f"{_fmt(ratios.get('wall_seconds'))} | {_fmt(ratios.get('p95_seconds'))} |")
    if LONG_STEPS in summary["races"]:
        lines += ["", f"long-steps: {LONG_STEPS_WORKLOAD['workflows']} workflows of 100 sequential activities per rep, "
                  f"after a {LONG_STEPS_WORKLOAD['warmup_workflows']}-workflow warmup."]
    failures = summary["failures"] + [f"{name}: {reason}" for name, race in summary["races"].items() for reason in race["reasons"]]
    if failures:
        lines += ["", *(f"- {failure}" for failure in failures)]
    return "\n".join(lines) + "\n"


def summary_handlers(config: dict[str, Any]):
    if config.get("native_source_abba"):
        return source_comparison_summary, render_source_comparison
    if config.get("instance_transition_abba"):
        return instance_transition_summary, render_instance_transition_summary
    if config.get("group_commit_abba"):
        return group_commit_summary, render_group_commit_summary
    return build_summary, render_summary


def _fmt(value: Any, suffix: str = "") -> str:
    if value is None:
        return "n/a"
    if isinstance(value, float):
        return f"{value:.3f}{suffix}"
    return f"{value}{suffix}"


def _pct(value: Any) -> str:
    return "n/a" if value is None else f"{value * 100:.1f}%"


def render_target_cpu(races: dict[str, Any]) -> list[str]:
    lines = [
        "",
        "### Target CPU during the timed reps",
        "",
        "Sampled every second on the target, which runs the system under test and its database. "
        "Percentages are of all target CPUs; p50 and p95 are over one-second intervals inside each rep's race window, "
        "and the mean is weighted by time. The run queue is runnable tasks, excluding the sampler.",
        "",
        "| Race | Slot | System | Samples | Idle p50 | Idle p95 | Idle mean | iowait p50 | iowait p95 | User p50 | System p50 | Steal mean | Run queue p50 / p95 | CPU by container |",
        "| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    gates = []
    for race, result in races.items():
        for slot in result["slots"]:
            cpu = slot.get("summary", {}).get("target_cpu")
            if not cpu:
                lines.append(f"| {race} | {slot['slot']} | {slot['system']} | 0 | n/a | n/a | n/a | n/a | n/a | n/a | n/a | n/a | n/a | not sampled |")
                continue
            containers = ", ".join(f"{name} {_pct(share)}" for name, share in list(cpu["container_cpu_fraction"].items())[:4])
            lines.append(
                f"| {race} | {slot['slot']} | {slot['system']} | {cpu['samples']} | {_pct(cpu['idle']['p50'])} | {_pct(cpu['idle']['p95'])} | "
                f"{_pct(cpu['idle']['mean'])} | {_pct(cpu['iowait']['p50'])} | {_pct(cpu['iowait']['p95'])} | {_pct(cpu['user']['p50'])} | "
                f"{_pct(cpu['system']['p50'])} | {_pct(cpu['steal']['mean'])} | {_fmt(cpu['run_queue']['p50'])} / {_fmt(cpu['run_queue']['p95'])} | "
                f"{containers or 'n/a'} |"
            )
            if race == "five-steps" and slot["system"] == "native-mysql":
                verdict = "meets" if cpu["idle"]["p50"] >= INSTANCE_LOCKING_IDLE_GATE else "is below"
                gates.append(
                    f"**#1683 gate:** during Native MySQL five-steps the target was {_pct(cpu['idle']['p50'])} idle at the median "
                    f"({_pct(cpu['idle']['mean'])} mean), which {verdict} the {INSTANCE_LOCKING_IDLE_GATE:.0%} idle CPU that per-instance "
                    "locking needs to be worth prototyping (docs/design/writer-lock-narrowing.md). This is one run."
                )
    if gates:
        lines.extend(["", *gates])
    return lines


def _digest_cell(text: Any, limit: int = 100) -> str:
    text = re.sub(r"\s+", " ", str(text or "")).strip()
    text = text if len(text) <= limit else text[:limit - 1] + "…"
    return "`" + text.replace("`", "'").replace("|", "\\|") + "`"


def _seconds(value: Any) -> str:
    return _fmt(None if value is None else float(value))


def render_prepared_statements(prepared: dict[str, Any]) -> list[str]:
    totals = prepared.get("totals", {})
    total_seconds = totals.get("total_seconds") or 0
    commands = "; ".join(
        f"{row['command'].removeprefix('statement/')} {int(row['calls'])} calls, {_seconds(row.get('total_seconds'))} s, "
        f"{_seconds(row.get('cpu_seconds'))} s CPU"
        for row in prepared.get("commands", [])[:6]
    )
    lines = [
        "",
        "Prepared statements (Native's reads and writes over the binary protocol, which the digest table does not hold): "
        f"{_fmt(None if totals.get('calls') is None else int(totals['calls']))} executions of "
        f"{_fmt(None if totals.get('statements') is None else int(totals['statements']))} statements, "
        f"{_seconds(totals.get('total_seconds'))} s total, {_seconds(totals.get('cpu_seconds'))} s CPU, "
        f"{_fmt(None if totals.get('rows_examined') is None else int(totals['rows_examined']))} rows examined; "
        f"{_pct(totals.get('coverage'))} of `statement/com/Execute`.",
    ]
    if commands:
        lines.extend(["", f"By command: {commands}."])
    header = [
        "| Prepared statement | Calls | Total s | Share | Mean ms | CPU s | Lock s | Rows examined | Rows affected | Rows sent | No index |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]

    def row_line(row: dict[str, Any]) -> str:
        calls, seconds = int(row.get("calls") or 0), float(row.get("total_seconds") or 0)
        return (
            f"| {_digest_cell(row.get('statement'), 160)} | {calls} | {_fmt(seconds)} | "
            f"{_pct(seconds / total_seconds if total_seconds else None)} | {_fmt(seconds * 1000 / calls if calls else None)} | "
            f"{_seconds(row.get('cpu_seconds'))} | {_seconds(row.get('lock_seconds'))} | "
            + " | ".join(_fmt(None if row.get(key) is None else int(row[key]))
                         for key in ("rows_examined", "rows_affected", "rows_sent", "no_index_used"))
            + " |"
        )

    for title, key, limit in (("by total time", "by_total_time", 15), ("by CPU time", "by_cpu_time", 10)):
        if prepared.get(key):
            lines.extend(["", f"Top prepared statements {title}:", "", *header])
            lines.extend(row_line(row) for row in prepared[key][:limit])
    if prepared.get("triggers"):
        lines.extend(["", "| Trigger | Calls | Total s | CPU s |", "| --- | ---: | ---: | ---: |"])
        lines.extend(
            f"| `{row.get('trigger')}` | {int(row.get('calls') or 0)} | {_seconds(row.get('total_seconds'))} | {_seconds(row.get('cpu_seconds'))} |"
            for row in prepared["triggers"]
        )
    return lines


def close_observation_sentence(config: dict[str, Any]) -> str:
    """How each side's closes were observed. Runs before Server #1683 listed native workflows."""
    interval = config.get("native_poll_interval_ms")
    if interval is not None and not config.get("native_close_observation"):
        return (f"Temporal closes are observed through its close-event long poll; native closes by listing running workflows every {interval} ms, "
                "which can only delay a native close, and that list is part of the native database load.")
    return ("Each side observes each workflow's close through a per-workflow long poll: Temporal's close-event history long poll, "
            "and the native run's history long poll (`wait_new_event`) up to the run's terminal event. "
            "The native Server answers only after the history commit, so the poll can only delay a native close.")


def render_mysql_statements(races: dict[str, Any]) -> list[str]:
    lines: list[str] = []
    for race, result in races.items():
        for slot in result["slots"]:
            digests = slot.get("mysql_statements")
            if not digests:
                continue
            totals, delta = digests.get("totals", {}), digests.get("status_delta", {})
            total_seconds = totals.get("total_seconds") or 0
            lines.extend([
                "",
                f"### Native MySQL statements, {race} slot {slot['slot']} (timed reps)",
                "",
                f"{_fmt(None if totals.get('calls') is None else int(totals['calls']))} statements, {_fmt(totals.get('total_seconds'))} s total latency, "
                f"{_fmt(totals.get('lock_seconds'))} s lock time. InnoDB row lock waits: {delta.get('Innodb_row_lock_waits', 'n/a')} "
                f"({delta.get('Innodb_row_lock_time', 'n/a')} ms); "
                f"redo log fsyncs {delta.get('Innodb_os_log_fsyncs', 'n/a')}; data fsyncs {delta.get('Innodb_data_fsyncs', 'n/a')}.",
                "",
                "| Statement digest | Calls | Total s | Share | Mean ms | Lock s | CPU s | Rows examined |",
                "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
            ])
            for row in digests.get("statements", [])[:10]:
                calls, seconds = row.get("calls") or 0, row.get("total_seconds") or 0
                lines.append(
                    f"| {_digest_cell(row.get('digest'))} | {calls} | {_fmt(float(seconds))} | "
                    f"{_pct(seconds / total_seconds if total_seconds else None)} | {_fmt(seconds * 1000 / calls if calls else None)} | "
                    f"{_fmt(float(row.get('lock_seconds') or 0))} | {_seconds(row.get('cpu_seconds'))} | {row.get('rows_examined', 'n/a')} |"
                )
            if digests.get("prepared"):
                lines.extend(render_prepared_statements(digests["prepared"]))
    return lines


def render_summary(summary: dict[str, Any]) -> str:
    config = summary["config"]
    provenance = summary["provenance"]
    hosts = provenance.get("hosts", {})
    if summary["usable"]:
        status = "USABLE" if summary["publishable"] else "USABLE (not publishable: local stand-in or idle check not enforced)"
    else:
        reasons = list(summary["failures"]) + [reason for race in summary["races"].values() for reason in race["headline"]["reasons"]]
        status = "UNUSABLE: " + "; ".join(reasons)
    lines = [
        "## Temporal comparison race",
        "",
        status,
        "",
        f"Target `{config.get('target_plan') or 'unspecified'}`, driver `{config.get('driver_plan') or 'unspecified'}`, region `{config.get('region') or 'unspecified'}`.",
        f"Native Server source `{provenance.get('native_source_sha', 'unknown')}`; harness `{provenance.get('sha', 'unknown')}`.",
        f"Durable Workflow PHP SDK {provenance.get('sdks', {}).get('durable-workflow/sdk', 'unknown')}; "
        f"Temporal PHP SDK {provenance.get('sdks', {}).get('temporal/sdk', 'unknown')} on RoadRunner {provenance.get('roadrunner_version', 'unknown')}; "
        f"{provenance.get('temporal_version', 'Temporal version unknown')}.",
        "The Durable Workflow PHP SDK changed from 3.50.0 to 3.70.0 with the run of 27 December 2026. "
        "A jump between that run and the ones before it isn't the Server's alone.",
        f"Each race: {config['workflows']} workflows of five sequential {config['step_milliseconds']} ms steps, "
        f"{config['workers']} workers per system, {config['reps']} reps after a {config['warmup_workflows']}-workflow warmup. "
        f"Order per race: {', '.join(config['system_order'])}; fresh database volumes for each.",
        "",
        "### Slowest native backend against Temporal",
        "",
        "| Race | Slowest backend | Native median s | Temporal median s | Ratio | Temporal drift | Usable |",
        "| --- | --- | ---: | ---: | ---: | ---: | --- |",
    ]
    for race, result in summary["races"].items():
        headline = result["headline"]
        lines.append(
            f"| {race} | {headline['slowest_native_backend'] or 'n/a'} | {_fmt(headline['slowest_native_seconds'])} | "
            f"{_fmt(headline['temporal_reference_seconds'])} | {_fmt(headline['ratio_slowest_native_to_temporal'])} | "
            f"{_fmt(None if headline['temporal_drift_fraction'] is None else headline['temporal_drift_fraction'] * 100, '%')} | "
            f"{'yes' if headline['usable'] else 'no'} |"
        )
    lines.extend([
        "",
        "A ratio below 1 means the slowest native backend finished the race faster than Temporal. "
        "The Temporal median is the mean of its two runs, before and after the native backends.",
        "",
        "### Every system",
        "",
        "| Race | Slot | System | Median race s | Min s | Max s | Spread | Median p50 workflow s | Median p95 workflow s | Clean reps |",
        "| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ])
    for race, result in summary["races"].items():
        for slot in result["slots"]:
            row = slot["summary"]
            spread = None if row["spread_fraction"] is None else row["spread_fraction"] * 100
            lines.append(
                f"| {race} | {slot['slot']} | {slot['system']} | {_fmt(row['median_race_seconds'])} | {_fmt(row['min_race_seconds'])} | "
                f"{_fmt(row['max_race_seconds'])} | {_fmt(spread, '%')} | {_fmt(row['median_p50_workflow_seconds'])} | "
                f"{_fmt(row['median_p95_workflow_seconds'])} | {row['clean_reps']}/{row['reps']} |"
            )
    lines.extend(render_target_cpu(summary["races"]))
    lines.extend(render_mysql_statements(summary["races"]))
    lines.extend(["", "### Hosts", "", "| Role | CPU | vCPUs | Memory GiB | OS | Kernel | Docker |", "| --- | --- | ---: | ---: | --- | --- | --- |"])
    for role, host in hosts.items():
        memory = host.get("memory_bytes")
        lines.append(
            f"| {role} | {host.get('cpu_model', 'unknown')} | {host.get('cpus', 'n/a')} | "
            f"{_fmt(None if memory is None else memory / 1073741824)} | {host.get('os', 'unknown')} | {host.get('kernel', 'unknown')} | {host.get('docker', 'unknown')} |"
        )
    lines.extend([
        "",
        "Race time runs from the first start request to the last observed close, on the driver's clock. "
        f"{close_observation_sentence(config)} Every database keeps default durability (fsync on commit); MySQL refuses connections without TLS.",
        "Every rep is in summary.json. A single run is not a publishable claim; calibration (#1081 stage 2) sets the noise band.",
        "",
    ])
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# Docker hosts


class DockerHost:
    """One Docker engine: local, or reached as ssh://user@address."""

    def __init__(self, role: str, host: str | None) -> None:
        self.role = role
        self.host = host or None

    @property
    def env(self) -> dict[str, str]:
        env = dict(os.environ)
        if self.host:
            env["DOCKER_HOST"] = self.host
        return env

    def run(self, *args: str, timeout: float = 600, check: bool = True, capture: bool = True, input_text: str | None = None) -> subprocess.CompletedProcess[str]:
        result = subprocess.run(
            ["docker", *args],
            env=self.env,
            text=True,
            input=input_text,
            stdout=subprocess.PIPE if capture else None,
            stderr=subprocess.PIPE if capture else None,
            timeout=timeout,
            check=False,
        )
        if check and result.returncode != 0:
            raise RuntimeError(f"{self.role}: docker {' '.join(shlex.quote(a) for a in args)} failed ({result.returncode}): {(result.stderr or '').strip()[-2000:]}")
        return result

    def same_engine(self, other: "DockerHost") -> bool:
        return self.host == other.host


class Compose:
    def __init__(self, docker: DockerHost, project: str, files: list[Path], env: dict[str, str], profile: str | None = None) -> None:
        self.docker = docker
        self.project = project
        self.files = files
        self.extra_env = env
        self.profile = profile

    def command(self, *args: str) -> list[str]:
        command = ["compose", "-p", self.project]
        for path in self.files:
            command += ["-f", str(path)]
        if self.profile:
            command += ["--profile", self.profile]
        return [*command, *args]

    def run(self, *args: str, timeout: float = 900, check: bool = True, capture: bool = True) -> subprocess.CompletedProcess[str]:
        env = {**self.docker.env, **self.extra_env}
        result = subprocess.run(["docker", *self.command(*args)], env=env, text=True,
                                stdout=subprocess.PIPE if capture else None, stderr=subprocess.PIPE if capture else None,
                                timeout=timeout, check=False)
        if check and result.returncode != 0:
            raise RuntimeError(f"{self.docker.role}: docker {' '.join(self.command(*args))} failed ({result.returncode}): {(result.stderr or '').strip()[-2000:]}")
        return result

    def config(self) -> dict[str, Any]:
        return json.loads(self.run("config", "--format", "json").stdout)

    def volumes(self) -> list[str]:
        result = self.docker.run("volume", "ls", "-q", "--filter", f"label=com.docker.compose.project={self.project}")
        return [line for line in result.stdout.splitlines() if line.strip()]


def process_ticks(snapshot: str) -> dict[tuple[int, int], tuple[str, int]]:
    """Keep comm and CPU ticks, keyed by PID and process start time."""
    processes: dict[tuple[int, int], tuple[str, int]] = {}
    for line in snapshot.splitlines():
        prefix, separator, data = line.rpartition(") ")
        pid, opening, name = prefix.partition(" (")
        fields = data.split()
        if not separator or not opening or not pid.isascii() or not pid.isdecimal() or len(fields) < 20:
            continue
        try:
            start, user, system = (int(fields[index]) for index in (19, 11, 12))
        except ValueError:
            continue
        command = re.sub(r"[^A-Za-z0-9._/+ -]", "?", name)[:15]
        processes[int(pid), start] = (command, user + system)
    return processes


def guest_process_activity(before: str, after: str, total: int) -> list[dict[str, Any]]:
    starting = process_ticks(before)
    ticks: dict[str, int] = {}
    for identity, (command, ending) in process_ticks(after).items():
        if identity in starting and ending > starting[identity][1]:
            ticks[command] = ticks.get(command, 0) + ending - starting[identity][1]
    top = sorted(ticks.items(), key=lambda item: (-item[1], item[0]))[:5]
    return [{"command": command, "cpu_ticks": count, "host_cpu_fraction": round(count / total, 4) if total > 0 else None}
            for command, count in top]


def preflight(docker: DockerHost, image: str, name: str, seconds: int, deadline: float,
              sample_names: set[str], guest_process_diagnostics: bool = False) -> dict[str, Any]:
    """CPU use over an idle window, CPU model and other running containers."""
    script = (
        "head -n1 /proc/stat; sleep {s}; head -n1 /proc/stat; cat /proc/loadavg; "
        "grep -m1 'model name' /proc/cpuinfo || true"
    ).format(s=seconds)
    guest_options = []
    if guest_process_diagnostics:
        guest_options = ["--pid", "host", "--user", "65534:65534", "--read-only",
                         "--cap-drop", "ALL", "--security-opt", "no-new-privileges"]
        script = (GUEST_PROCESS_SNAPSHOT + "snapshot; printf 'DW_HOST_CPU\n'; " + script
                  + "; printf 'DW_PROCESS_AFTER\n'; snapshot")
    try:
        result = docker.run("run", "--rm", "--init", "--name", name, "--network", "none", "--pull", "never",
                            "--cpus", "0.25", "--memory", "64m", "--pids-limit", "16",
                            *guest_options, "--entrypoint", "sh", image, "-c", script,
                            timeout=max(0.001, deadline - time.monotonic() - IDLE_CLEANUP_SECONDS))
    except subprocess.TimeoutExpired:
        # The Docker CLI can time out while the short-lived sampler still exits on the engine.
        try:
            docker.run("rm", "-f", name, check=False, timeout=max(0.001, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            pass
        raise
    telemetry = result.stdout
    if guest_process_diagnostics:
        before, _, telemetry = telemetry.partition("DW_HOST_CPU\n")
        telemetry, _, after = telemetry.partition("DW_PROCESS_AFTER\n")
    lines = telemetry.splitlines()
    busy = None
    steal = None
    cpu_activity = None
    total = 0
    if len(lines) >= 2 and lines[0].startswith("cpu ") and lines[1].startswith("cpu "):
        first = [int(value) for value in lines[0].split()[1:]]
        second = [int(value) for value in lines[1].split()[1:]]
        delta = [b - a for a, b in zip(first, second)]
        total = sum(delta[:8])
        idle = delta[3] + delta[4]
        if total > 0:
            busy = round((total - idle) / total, 4)
            steal = round(delta[7] / total, 4)
            cpu_activity = {
                "user": round((delta[0] + delta[1]) / total, 4),
                "kernel": round((delta[2] + delta[5] + delta[6]) / total, 4),
                "iowait": round(delta[4] / total, 4),
            }
    containers = docker.run("ps", "--format", "{{.Names}}", timeout=max(0.001, deadline - time.monotonic())).stdout.split()
    # A previous slot's remaining containers are active work too.
    others = [container for container in containers if container not in sample_names]
    check = {
        "role": docker.role,
        "measured_at": utc_now(),
        "window_seconds": seconds,
        "cpu_busy_fraction": busy,
        "cpu_steal_fraction": steal,
        "cpu_activity_fraction": cpu_activity,
        "loadavg": lines[2] if len(lines) > 2 else None,
        "cpu_model": lines[3].split(":", 1)[1].strip() if len(lines) > 3 and ":" in lines[3] else None,
        "running_containers": len(others),
    }
    if guest_process_diagnostics:
        check["guest_process_activity"] = guest_process_activity(before, after, total)
    return check


def wait_for_idle_hosts(probes: list[tuple[DockerHost, str, str]], args: argparse.Namespace,
                        slot: str, provenance: dict[str, Any]) -> None:
    deadline = time.monotonic() + args.idle_wait_seconds
    errors = ["the idle wait expired before both hosts could be sampled"]
    measured_rejections: dict[str, list[str]] = {}
    attempt = 0
    run_id = uuid4().hex[:12]
    with ThreadPoolExecutor(max_workers=len(probes)) as pool:
        while time.monotonic() + args.idle_seconds + IDLE_CLEANUP_SECONDS < deadline:
            attempt += 1
            named_probes = [(host, image, f"{name}-{run_id}-{attempt}") for host, image, name in probes]
            sample_names = {name for _, _, name in named_probes}
            samples = [pool.submit(preflight, host, image, name, args.idle_seconds, deadline, sample_names,
                                   args.guest_process_diagnostics)
                       for host, image, name in named_probes]
            errors = []
            for (host, _, _), sample in zip(probes, samples):
                try:
                    check = sample.result()
                except subprocess.TimeoutExpired:
                    check = {"role": host.role, "measured_at": utc_now(), "error": "idle sample timed out"}
                provenance["preflight"].append({"slot": slot, "attempt": attempt, **check})
                if check.get("cpu_model"):
                    provenance["hosts"][host.role].setdefault("cpu_model", check["cpu_model"])
                rejections = busy_host_errors(check, args.idle_cpu_threshold)
                if check.get("cpu_busy_fraction") is not None:
                    measured_rejections[host.role] = rejections
                errors.extend(rejections)
            if not errors:
                return
            if args.allow_busy_hosts:
                log("idle check not enforced: " + "; ".join(errors))
                return
    earlier_measurements = [reason for reasons in measured_rejections.values() for reason in reasons if reason not in errors]
    detail = "; ".join(errors)
    if earlier_measurements:
        detail += "; most recent measured refusals: " + "; ".join(earlier_measurements)
    raise RuntimeError(f"hosts did not become idle in {args.idle_wait_seconds}s: {detail}")


SQLITE_FILE_STATE = (
    "cd /app/database && for f in database.sqlite database.sqlite-wal; do "
    "printf '%s=%s ' \"$f\" \"$(stat -c %s \"$f\" 2>/dev/null || echo 0)\"; done; "
    "printf 'checkpoints=%s' \"$(od -An -tu4 --endian=big -j12 -N4 database.sqlite-wal 2>/dev/null | tr -d ' ' || echo 0)\""
)


def sqlite_file_state(compose: "Compose") -> dict[str, int] | None:
    """Native SQLite file sizes and WAL checkpoint count after a rep (#1671).

    The WAL file never shrinks, so its size is the high-water mark so far; the
    header's checkpoint sequence counts WAL resets. Diagnostics only: a failure
    to read them never fails the rep.
    """
    try:
        result = compose.run("exec", "-T", "native-sqlite", "bash", "-c", SQLITE_FILE_STATE, timeout=30, check=False)
    except (subprocess.SubprocessError, OSError):
        return None
    pairs = dict(item.split("=", 1) for item in result.stdout.split() if "=" in item)
    try:
        return {"database_bytes": int(pairs["database.sqlite"]), "wal_bytes": int(pairs["database.sqlite-wal"]),
                "wal_checkpoints": int(pairs.get("checkpoints") or 0)}
    except (KeyError, ValueError):
        return None


# Target CPU during each rep (#1683): is the 2-vCPU target saturated, or is
# there idle CPU that overlapping writers could use? One small container on
# the target appends a line per second with the host's aggregate /proc/stat
# CPU counters, the run queue and each container's cgroup CPU time. The
# Docker daemon timestamps every line, so each rep's window is cut from the
# same samples afterwards. The cost is three short processes a second; the
# sampler's own cgroup time is reported with the other containers.
CPU_SAMPLER_MAX_SAMPLES = 4 * 3600
CPU_SAMPLER = r"""
n=0
while [ "$n" -lt {max_samples} ]; do
  n=$((n + 1))
  grep -E '^(cpu|procs_running|procs_blocked) ' /proc/stat | tr '\n' ' '
  for f in /sys/fs/cgroup/system.slice/docker-*.scope/cpu.stat /sys/fs/cgroup/docker/*/cpu.stat; do
    [ -r "$f" ] || continue
    read -r key usec < "$f" || continue
    [ "$key" = usage_usec ] || continue
    id=${{f%/cpu.stat}}; id=${{id##*/}}; id=${{id#docker-}}; id=${{id%.scope}}
    printf 'G %s %s ' "$id" "$usec"
  done
  printf '\n'
  sleep 1
done
""".format(max_samples=CPU_SAMPLER_MAX_SAMPLES)
# /proc/stat counts in USER_HZ (100 a second on Linux); cgroup v2 counts in
# microseconds.
USEC_PER_JIFFY = 10_000
CPU_INTERVAL_FIELDS = ("seconds", "user", "system", "idle", "iowait", "steal", "run_queue", "blocked")
# Per-instance transition locking (#1683, docs/design/writer-lock-narrowing.md)
# is worth prototyping only with at least this much idle target CPU during the
# Native MySQL five-step race.
INSTANCE_LOCKING_IDLE_GATE = 0.30


def start_cpu_sampler(target: DockerHost, image: str, name: str) -> bool:
    """Start the target CPU sampler; a failure only loses the diagnostics."""
    try:
        target.run("run", "-d", "--init", "--name", name, "--network", "none", "--pull", "never",
                   "--cgroupns", "host", "--read-only", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
                   "--user", "65534:65534", "--cpus", "0.1", "--memory", "16m", "--pids-limit", "8",
                   "--log-opt", "max-size=50m", "--entrypoint", "sh", image, "-c", CPU_SAMPLER, timeout=60)
    except (RuntimeError, subprocess.SubprocessError, OSError) as error:
        log(f"target CPU sampler did not start: {error}")
        return False
    return True


def collect_cpu_sampler(target: DockerHost, name: str) -> tuple[str, dict[str, str]]:
    """The sampler's timestamped lines and a container id to service name map, then remove it."""
    text, names = "", {}
    try:
        text = target.run("logs", "--timestamps", name, timeout=120, check=False).stdout or ""
        listing = target.run("ps", "--no-trunc", "--format", '{{.ID}}\t{{.Label "com.docker.compose.service"}}\t{{.Names}}',
                             timeout=60, check=False).stdout or ""
        for line in listing.splitlines():
            container, _, rest = line.partition("\t")
            service, _, container_name = rest.partition("\t")
            names[container] = "sampler" if container_name == name else (service or container_name)
    except (subprocess.SubprocessError, OSError) as error:
        log(f"target CPU sampler could not be read: {error}")
    finally:
        try:
            target.run("rm", "-f", name, timeout=60, check=False)
        except (subprocess.SubprocessError, OSError):
            pass
    return text, names


def docker_timestamp(value: str) -> float | None:
    """Seconds since the epoch from a Docker RFC 3339 timestamp with nanoseconds."""
    match = re.fullmatch(r"(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(\.\d+)?Z", value)
    if not match:
        return None
    whole = datetime.strptime(match.group(1), "%Y-%m-%dT%H:%M:%S").replace(tzinfo=timezone.utc).timestamp()
    return whole + (float(match.group(2)) if match.group(2) else 0.0)


def parse_cpu_samples(text: str) -> list[dict[str, Any]]:
    """Samples from the sampler's `docker logs --timestamps` output; malformed lines are skipped."""
    samples = []
    for line in text.splitlines():
        stamp, _, data = line.partition(" ")
        at = docker_timestamp(stamp)
        fields = data.split()
        if at is None or len(fields) < 9 or fields[0] != "cpu":
            continue
        try:
            cpu = [int(value) for value in fields[1:9]]
            index = 9
            while index < len(fields) and fields[index].isdecimal():
                index += 1
            rest = fields[index:]
            counters = dict(zip(rest[0:4:2], rest[1:4:2]))
            running, blocked = int(counters["procs_running"]), int(counters["procs_blocked"])
            groups = {}
            for position in range(4, len(rest) - 2, 3):
                if rest[position] == "G":
                    groups[rest[position + 1]] = int(rest[position + 2])
        except (KeyError, ValueError):
            continue
        samples.append({"at": at, "cpu": cpu, "procs_running": running, "procs_blocked": blocked, "cgroups": groups})
    samples.sort(key=lambda sample: sample["at"])
    return samples


def cpu_window(samples: list[dict[str, Any]], start: Any, end: Any, names: dict[str, str]) -> dict[str, Any] | None:
    """Target CPU over the sampled intervals that lie wholly inside [start, end].

    Fractions are of all target CPUs. The run queue is the kernel's count of
    runnable tasks at each interval's end, less the sampler's own reader.
    """
    if not isinstance(start, (int, float)) or not isinstance(end, (int, float)) or end <= start:
        return None
    inside = [sample for sample in samples if start <= sample["at"] <= end]
    intervals, jiffies, cgroup_usec = [], 0, {}
    for before, after in zip(inside, inside[1:]):
        delta = [b - a for a, b in zip(before["cpu"], after["cpu"])]
        total = sum(delta)
        if total <= 0 or any(value < 0 for value in delta):
            continue
        user, nice, system, idle, iowait, irq, softirq, steal = delta
        intervals.append([round(after["at"] - before["at"], 3), round((user + nice) / total, 4),
                          round((system + irq + softirq) / total, 4), round(idle / total, 4),
                          round(iowait / total, 4), round(steal / total, 4),
                          max(0, after["procs_running"] - 1), after["procs_blocked"]])
        jiffies += total
        for container, usage in after["cgroups"].items():
            if container in before["cgroups"] and usage >= before["cgroups"][container]:
                name = names.get(container, "other")
                cgroup_usec[name] = cgroup_usec.get(name, 0) + usage - before["cgroups"][container]
    if not intervals:
        return None
    return {"fields": list(CPU_INTERVAL_FIELDS), "intervals": intervals, "jiffies": jiffies, "cgroup_usec": cgroup_usec}


def cpu_summary(windows: list[dict[str, Any] | None]) -> dict[str, Any] | None:
    """Pool rep windows: median and p95 per interval, plus the jiffy-weighted mean."""
    windows = [window for window in windows if window and window.get("intervals")]
    if not windows:
        return None
    intervals = [interval for window in windows for interval in window["intervals"]]
    column = {field: [row[index] for row in intervals] for index, field in enumerate(CPU_INTERVAL_FIELDS)}
    weights = column["seconds"]
    summary: dict[str, Any] = {"samples": len(intervals), "reps": len(windows), "seconds": round(sum(weights), 3)}
    for field in ("user", "system", "idle", "iowait", "steal"):
        summary[field] = {
            "p50": percentile(column[field], 0.50),
            "p95": percentile(column[field], 0.95),
            "mean": round(sum(value * weight for value, weight in zip(column[field], weights)) / sum(weights), 4) if sum(weights) else None,
        }
    for field in ("run_queue", "blocked"):
        summary[field] = {"p50": percentile(column[field], 0.50), "p95": percentile(column[field], 0.95),
                          "max": max(column[field])}
    jiffies = sum(window["jiffies"] for window in windows)
    usage: dict[str, int] = {}
    for window in windows:
        for name, usec in window["cgroup_usec"].items():
            usage[name] = usage.get(name, 0) + usec
    summary["container_cpu_fraction"] = {
        name: round(usec / (jiffies * USEC_PER_JIFFY), 4)
        for name, usec in sorted(usage.items(), key=lambda item: (-item[1], item[0]))
    } if jiffies else {}
    return summary


def attach_target_cpu(record: dict[str, Any], text: str, names: dict[str, str], output: Path, label: str) -> None:
    """Cut each rep's window from the sampler's lines and keep the raw lines as an artifact."""
    (output / "cpu").mkdir(exist_ok=True)
    (output / "cpu" / f"{label}-target.log").write_text(text)
    samples = parse_cpu_samples(text)
    for result in record["reps"]:
        result["target_cpu"] = cpu_window(samples, result.get("first_start_sent_at"), result.get("last_close_observed_at"), names)
        (output / "reps" / f"{label}-{result['name']}.json").write_text(json.dumps(result, indent=2) + "\n")


# Statement digests for the Native MySQL slots (#1683): the top statements by
# total latency, with lock time, over the timed reps only. performance_schema
# and its digest consumer are on by default in MySQL 8.0; resetting the
# summaries after the warmup changes no schema and no durability setting.
#
# Native sends its reads and writes as server-side prepared statements
# (COM_STMT_EXECUTE). MySQL records those as `statement/com/Execute` without a
# digest, so the digest summary holds only text-protocol statements: COMMIT,
# BEGIN, savepoints and SET TRANSACTION. The DML is in
# prepared_statements_instances, one row per statement per connection, which
# the harness sums by statement text. Native's pool keeps its prepared
# statements cached for the connection's life (src/statement_cache.rs), so the
# instances outlive the reps; the per-command totals give the coverage.
# The reset also turns on the statement CPU consumer (off by default) for this
# server's lifetime, so every summary reports CPU time next to wall time.
MYSQL_DIGEST_RESET = (
    "UPDATE performance_schema.setup_consumers SET ENABLED='YES' WHERE NAME='events_statements_cpu'; "
    "TRUNCATE TABLE performance_schema.events_statements_summary_by_digest; "
    "TRUNCATE TABLE performance_schema.prepared_statements_instances; "
    "TRUNCATE TABLE performance_schema.events_statements_summary_by_program; "
    "TRUNCATE TABLE performance_schema.events_statements_summary_global_by_event_name"
)
# Com_* counters are not in performance_schema.global_status on MySQL 8.0;
# the COMMIT digest counts commits instead.
MYSQL_STATUS_NAMES = ("Innodb_row_lock_waits", "Innodb_row_lock_time", "Innodb_data_fsyncs",
                      "Innodb_os_log_fsyncs", "Questions")
MYSQL_STATUS = (
    "SELECT JSON_OBJECT('status', JSON_OBJECTAGG(VARIABLE_NAME, VARIABLE_VALUE)) "
    "FROM performance_schema.global_status WHERE VARIABLE_NAME IN ("
    + ", ".join(f"'{name}'" for name in MYSQL_STATUS_NAMES) + ")"
)
MYSQL_DIGEST_LIMIT = 15
MYSQL_DIGESTS = (
    "SELECT JSON_OBJECT('digest', LEFT(DIGEST_TEXT, 400), 'calls', COUNT_STAR, "
    "'total_seconds', SUM_TIMER_WAIT / 1e12, 'lock_seconds', SUM_LOCK_TIME / 1e12, 'cpu_seconds', SUM_CPU_TIME / 1e12, "
    "'max_seconds', MAX_TIMER_WAIT / 1e12, 'rows_examined', SUM_ROWS_EXAMINED, "
    "'rows_affected', SUM_ROWS_AFFECTED, 'rows_sent', SUM_ROWS_SENT) "
    "FROM performance_schema.events_statements_summary_by_digest WHERE SCHEMA_NAME = 'durable_workflow' "
    f"ORDER BY SUM_TIMER_WAIT DESC LIMIT {MYSQL_DIGEST_LIMIT}; "
    "SELECT JSON_OBJECT('totals', JSON_OBJECT('calls', SUM(COUNT_STAR), 'total_seconds', SUM(SUM_TIMER_WAIT) / 1e12, "
    "'lock_seconds', SUM(SUM_LOCK_TIME) / 1e12, 'cpu_seconds', SUM(SUM_CPU_TIME) / 1e12)) "
    "FROM performance_schema.events_statements_summary_by_digest WHERE SCHEMA_NAME = 'durable_workflow'"
)
MYSQL_PREPARED_LIMIT = 15
_PREPARED_COLUMNS = (
    "'statement', LEFT(SQL_TEXT, 600), 'calls', SUM(COUNT_EXECUTE), "
    "'total_seconds', SUM(SUM_TIMER_EXECUTE) / 1e12, 'cpu_seconds', SUM(SUM_CPU_TIME) / 1e12, "
    "'lock_seconds', SUM(SUM_LOCK_TIME) / 1e12, 'max_seconds', MAX(MAX_TIMER_EXECUTE) / 1e12, "
    "'rows_examined', SUM(SUM_ROWS_EXAMINED), 'rows_affected', SUM(SUM_ROWS_AFFECTED), 'rows_sent', SUM(SUM_ROWS_SENT), "
    "'no_index_used', SUM(SUM_NO_INDEX_USED), 'tmp_tables', SUM(SUM_CREATED_TMP_TABLES), "
    "'sort_rows', SUM(SUM_SORT_ROWS), 'reprepares', SUM(COUNT_REPREPARE), 'connections', COUNT(*)"
)
_PREPARED_FROM = (
    "FROM performance_schema.prepared_statements_instances WHERE OWNER_OBJECT_TYPE IS NULL "
    "GROUP BY SQL_TEXT HAVING SUM(COUNT_EXECUTE) > 0"
)
MYSQL_PREPARED = (
    f"SELECT JSON_OBJECT('by', 'time', {_PREPARED_COLUMNS}) {_PREPARED_FROM} "
    f"ORDER BY SUM(SUM_TIMER_EXECUTE) DESC LIMIT {MYSQL_PREPARED_LIMIT}; "
    f"SELECT JSON_OBJECT('by', 'cpu', {_PREPARED_COLUMNS}) {_PREPARED_FROM} "
    f"ORDER BY SUM(SUM_CPU_TIME) DESC LIMIT {MYSQL_PREPARED_LIMIT}; "
    "SELECT JSON_OBJECT('prepared_totals', JSON_OBJECT('statements', COUNT(DISTINCT SQL_TEXT), 'calls', SUM(COUNT_EXECUTE), "
    "'total_seconds', SUM(SUM_TIMER_EXECUTE) / 1e12, 'cpu_seconds', SUM(SUM_CPU_TIME) / 1e12, "
    "'rows_examined', SUM(SUM_ROWS_EXAMINED), 'rows_affected', SUM(SUM_ROWS_AFFECTED))) "
    "FROM performance_schema.prepared_statements_instances WHERE OWNER_OBJECT_TYPE IS NULL; "
    "SELECT JSON_OBJECT('command', EVENT_NAME, 'calls', COUNT_STAR, 'total_seconds', SUM_TIMER_WAIT / 1e12, "
    "'cpu_seconds', SUM_CPU_TIME / 1e12) FROM performance_schema.events_statements_summary_global_by_event_name "
    "WHERE COUNT_STAR > 0 AND EVENT_NAME LIKE 'statement/%' ORDER BY SUM_TIMER_WAIT DESC LIMIT 12; "
    "SELECT JSON_OBJECT('trigger', OBJECT_NAME, 'calls', COUNT_STAR, 'total_seconds', SUM_TIMER_WAIT / 1e12, "
    "'cpu_seconds', SUM_CPU_TIME / 1e12, 'rows_examined', SUM_ROWS_EXAMINED) "
    "FROM performance_schema.events_statements_summary_by_program "
    "WHERE OBJECT_TYPE = 'TRIGGER' AND OBJECT_SCHEMA = 'durable_workflow' AND COUNT_STAR > 0 ORDER BY SUM_TIMER_WAIT DESC LIMIT 10"
)


def mysql_json_rows(compose: "Compose", sql: str) -> list[dict[str, Any]]:
    """Run root SQL in the race's MySQL container; each output line is one JSON object."""
    result = compose.run("exec", "-T", "mysql", "sh", "-c",
                         'MYSQL_PWD="$MYSQL_ROOT_PASSWORD" exec mysql -uroot -N -B --raw -e "$1"', "sh", sql,
                         timeout=60)
    return [json.loads(line) for line in result.stdout.splitlines() if line.strip()]


def mysql_status(compose: "Compose") -> dict[str, int]:
    status = mysql_json_rows(compose, MYSQL_STATUS)[0]["status"]
    return {name: int(status[name]) for name in MYSQL_STATUS_NAMES if name in status}


def reset_mysql_digests(compose: "Compose") -> dict[str, int] | None:
    """Reset statement digests after the warmup and read the status counters; None if unavailable."""
    try:
        compose.run("exec", "-T", "mysql", "sh", "-c",
                    'MYSQL_PWD="$MYSQL_ROOT_PASSWORD" exec mysql -uroot -N -B -e "$1"', "sh", MYSQL_DIGEST_RESET,
                    timeout=60)
        return mysql_status(compose)
    except (RuntimeError, subprocess.SubprocessError, OSError, ValueError, KeyError, IndexError) as error:
        log(f"MySQL statement digests unavailable: {error}")
        return None


def _numbers(row: dict[str, Any]) -> dict[str, Any]:
    """JSON_OBJECT renders SUM() as a decimal; keep text fields and make the rest floats."""
    return {key: value if isinstance(value, str) or value is None else float(value) for key, value in row.items()}


def read_mysql_prepared(compose: "Compose") -> dict[str, Any] | None:
    """Prepared-statement executions since the reset: Native's reads and writes."""
    try:
        rows = mysql_json_rows(compose, MYSQL_PREPARED)
    except (RuntimeError, subprocess.SubprocessError, OSError, ValueError, KeyError, IndexError) as error:
        log(f"MySQL prepared statements could not be read: {error}")
        return None
    ranked = {"time": [], "cpu": []}
    for row in rows:
        if "statement" in row:
            ranked[row.pop("by")].append(_numbers(row))
    totals = next((row["prepared_totals"] for row in rows if "prepared_totals" in row), {})
    commands = [_numbers(row) for row in rows if "command" in row]
    executions = next((row["calls"] for row in commands if row["command"] == "statement/com/Execute"), None)
    totals = _numbers(totals)
    return {
        "by_total_time": ranked["time"],
        "by_cpu_time": ranked["cpu"],
        "totals": totals | {"coverage": totals["calls"] / executions if executions and totals.get("calls") is not None else None},
        "commands": commands,
        "triggers": [_numbers(row) for row in rows if "trigger" in row],
    }


def read_mysql_digests(compose: "Compose", before: dict[str, int]) -> dict[str, Any] | None:
    """Top statements by total latency since the reset, and status counter deltas."""
    try:
        rows = mysql_json_rows(compose, MYSQL_DIGESTS)
        after = mysql_status(compose)
    except (RuntimeError, subprocess.SubprocessError, OSError, ValueError, KeyError, IndexError) as error:
        log(f"MySQL statement digests could not be read: {error}")
        return None
    statements = [row for row in rows if "digest" in row]
    totals = next((row["totals"] for row in rows if "totals" in row), {})
    return {
        "statements": statements,
        "totals": {key: None if value is None else float(value) for key, value in totals.items()},
        "status_delta": {name: after[name] - before[name] for name in after if name in before},
        "prepared": read_mysql_prepared(compose),
    }


def warm_image(docker: DockerHost, image: str, name: str) -> None:
    docker.run("run", "--rm", "--init", "--name", name, "--network", "none", "--pull", "never",
               "--cpus", "0.5", "--memory", "128m", "--pids-limit", "32",
               "--entrypoint", "sh", image, "-c", "true", timeout=60)


def host_facts(docker: DockerHost) -> dict[str, Any]:
    info = json.loads(docker.run("info", "--format", "{{json .}}").stdout)
    compose = docker.run("compose", "version", "--short", check=False).stdout.strip()
    return {
        "docker": info.get("ServerVersion"),
        "compose": compose,
        "os": info.get("OperatingSystem"),
        "kernel": info.get("KernelVersion"),
        "architecture": info.get("Architecture"),
        "cpus": info.get("NCPU"),
        "memory_bytes": info.get("MemTotal"),
        "cgroup_driver": info.get("CgroupDriver"),
    }


def composer_versions(lock_path: Path) -> dict[str, str]:
    lock = json.loads(lock_path.read_text())
    return {package["name"]: package["version"] for package in lock.get("packages", [])}


def php_worker_directory(paired: bool) -> Path:
    return HARNESS / "workers" / ("sdk-php-v2" if paired else "sdk-php")


def verify_instance_worker(lock_path: Path, entrypoint: Path) -> str:
    lock = json.loads(lock_path.read_text())
    packages = [package for package in lock["packages"] if package["name"] == "durable-workflow/sdk"]
    if len(packages) == 1:
        package = packages[0]
        version, revision = INSTANCE_PHP_WORKER_PIN
        identity = (package["version"], package["source"]["reference"], package["dist"]["reference"])
        if identity == (version, revision, revision) and file_sha256(entrypoint) == INSTANCE_PHP_WORKER_ENTRYPOINT_SHA256:
            return version
    raise ValueError("instance transitions require the published PHP worker qualified for v2 and local activities")


def uv_lock_version(lock_path: Path, package: str) -> str | None:
    text = lock_path.read_text()
    match = re.search(r'\[\[package\]\]\nname = "' + re.escape(package) + r'"\nversion = "([^"]+)"', text)
    return match.group(1) if match else None


# ---------------------------------------------------------------------------
# run


def parse_list(value: str, allowed: tuple[str, ...] | list[str], name: str) -> list[str]:
    items = [item.strip() for item in value.split(",") if item.strip()]
    unknown = [item for item in items if item not in allowed]
    if not items or unknown or len(set(items)) != len(items):
        raise SystemExit(f"--{name} must be a comma-separated subset of {', '.join(allowed)}")
    return [item for item in allowed if item in items]


def bounded_int(value: str, name: str, low: int, high: int) -> int:
    if not re.fullmatch(r"\d+", value or "") or not low <= int(value) <= high:
        raise SystemExit(f"--{name} must be an integer from {low} to {high}")
    return int(value)


def run_command(args: argparse.Namespace) -> int:
    output = Path(args.output)
    if output.exists():
        raise SystemExit(f"Refusing to overwrite {output}.")
    races = parse_list(args.races, tuple(RACES), "races")
    backends = parse_list(args.backends, BACKENDS, "backends")
    workflows = bounded_int(str(args.workflows), "workflows", 1, 2000)
    reps = bounded_int(str(args.reps), "reps", 1, 15)
    workers = bounded_int(str(args.workers), "workers", 1, 32)
    step_ms = bounded_int(str(args.step_ms), "step-ms", 0, 1000)
    warmup = bounded_int(str(args.warmup_workflows), "warmup-workflows", 0, 2000)
    args.idle_seconds = bounded_int(str(args.idle_seconds), "idle-seconds", 1, 30)
    args.idle_wait_seconds = bounded_int(str(args.idle_wait_seconds), "idle-wait-seconds",
                                         args.idle_seconds + IDLE_CLEANUP_SECONDS + 1, 180)
    if not re.fullmatch(r"[a-z0-9][a-z0-9-]{0,40}", args.project_prefix):
        raise SystemExit("--project-prefix must be lowercase letters, digits and dashes")
    if bool(args.native_image) == bool(args.native_source):
        raise SystemExit("Give exactly one of --native-image or --native-source.")
    source_pair = args.baseline_native_source is not None
    paired = args.group_commit_abba or args.instance_transition_abba or source_pair
    approved_races = source_pair or races == list(DEFAULT_RACES) or (args.instance_transition_abba and races == ["five-steps"])
    if LONG_STEPS in races and not source_pair:
        raise SystemExit("long-steps runs only in a Native source A/B/B/A comparison.")
    if paired and (
        not args.target_docker_host or args.target_docker_host == args.driver_docker_host
        or backends != ["mysql"] or not args.native_source or args.local_stand_in or args.allow_busy_hosts
        or not approved_races or reps != 3 or workflows != 200
    ):
        raise SystemExit("The paired Native experiment needs a separate target, a source build, MySQL, a reviewed workload selection, 3 reps and 200 workflows.")
    baseline_source = Path(args.baseline_native_source).resolve() if source_pair else None
    native_source = Path(args.native_source).resolve() if args.native_source else None
    experiment = ("group-commit" if args.group_commit_abba else
                  "instance-transitions" if args.instance_transition_abba else None)
    if experiment:
        assert native_source is not None
        switch_errors = variant_switch_errors(native_source, experiment)
        if switch_errors:
            raise SystemExit("; ".join(switch_errors))
    if baseline_source:
        base_sha = clean_source_revision(baseline_source)
        candidate_sha = clean_source_revision(native_source)
        if base_sha == candidate_sha:
            raise SystemExit("The Native source comparison requires distinct revisions.")
    if args.instance_transition_abba and warmup == 0:
        raise SystemExit("Instance transitions require an untimed workload warmup to check scoped commits.")
    output.mkdir(parents=True)
    (output / "reps").mkdir()
    (output / "logs").mkdir()

    images = load_images_lock()
    errors = [error for dockerfile in HARNESS_DOCKERFILES for error in dockerfile_pin_errors(REPO_ROOT / dockerfile, images)]
    if errors:
        for error in errors:
            log(error)
        return 2

    driver = DockerHost("driver", args.driver_docker_host)
    target = DockerHost("target", args.target_docker_host)
    run_id = args.run_id or datetime.now(timezone.utc).strftime("%Y%m%dt%H%M%S")
    prefix = f"{args.project_prefix}-{run_id}"
    image_prefix = args.image_prefix
    stand_in = bool(args.local_stand_in)
    config = {
        "races": races,
        "backends": backends,
        "system_order": system_order(backends),
        "workflows": workflows,
        "reps": reps,
        "workers": workers,
        "step_milliseconds": step_ms,
        "warmup_workflows": warmup,
        "start_concurrency": args.start_concurrency,
        "native_close_observation": NATIVE_CLOSE_OBSERVATION,
        "drift_threshold": args.drift_threshold,
        "idle_cpu_threshold": args.idle_cpu_threshold,
        "idle_seconds": args.idle_seconds,
        "idle_wait_seconds": args.idle_wait_seconds,
        "idle_preflight_enforced": not args.allow_busy_hosts,
        "guest_process_diagnostics": args.guest_process_diagnostics,
        "local_stand_in": stand_in,
        "target_plan": args.target_plan,
        "driver_plan": args.driver_plan,
        "region": args.region,
        "temporal_port": args.temporal_port,
        "native_port": args.native_port,
    }
    if args.group_commit_abba:
        config["group_commit_abba"] = True
        config["system_order"] = ["native-mysql"] * len(GROUP_COMMIT_ORDER)
    if args.instance_transition_abba:
        config["instance_transition_abba"] = True
        config["system_order"] = ["native-mysql"] * len(INSTANCE_TRANSITIONS_ORDER)
    if source_pair:
        config["native_source_abba"] = True
        config["system_order"] = ["native-mysql"] * len(SOURCE_ORDER)
    (output / "config.json").write_text(json.dumps(config, indent=2) + "\n")

    sdk_php_dir = php_worker_directory(paired)
    provenance: dict[str, Any] = {
        **run_provenance(),
        "images_lock_sha256": file_sha256(IMAGES_LOCK),
        "images": {name: entry["ref"] for name, entry in images.items()},
        "sdks": {
            "durable-workflow/sdk": composer_versions(sdk_php_dir / COMPOSER_LOCK).get("durable-workflow/sdk"),
            "temporal/sdk": composer_versions(HARNESS / "workers/roadrunner/composer.lock").get("temporal/sdk"),
            "temporalio (load generator)": uv_lock_version(REPO_ROOT / "scripts/perf/uv.lock", "temporalio"),
        },
        "lock_files_sha256": {
            "workers/sdk-php/composer.lock": file_sha256(sdk_php_dir / COMPOSER_LOCK),
            "workers/roadrunner/composer.lock": file_sha256(HARNESS / "workers/roadrunner/composer.lock"),
            "scripts/perf/uv.lock": file_sha256(REPO_ROOT / "scripts/perf/uv.lock"),
        },
        "github_actions": github_actions_provenance_present(run_provenance()),
    }
    if native_source:
        provenance["native_source_sha"] = command_output(["git", "-C", str(native_source), "rev-parse", "HEAD"]) or "unknown"
    failures: list[str] = []
    slots: list[dict[str, Any]] = []

    try:
        built = build_images(driver, target, images, image_prefix, native_source, args.native_image,
                             args.cargo_build_jobs, provenance, sdk_php_dir)
        if baseline_source:
            built["native-baseline"] = build_native_source(driver, images, image_prefix, baseline_source, base_sha, args.cargo_build_jobs)
            copy_native_image(driver, target, built["native-baseline"])
            source_images = {}
            for variant, sha, ref in (("baseline", base_sha, built["native-baseline"]),
                                      ("candidate", candidate_sha, built["native"])):
                driver_id = driver.run("image", "inspect", "--format", "{{.Id}}", ref).stdout.strip()
                target_id = target.run("image", "inspect", "--format", "{{.Id}}", ref).stdout.strip()
                if not re.fullmatch(r"sha256:[0-9a-f]{64}", driver_id) or target_id != driver_id:
                    raise RuntimeError(f"{variant} image identity changed on the target")
                source_images[variant] = {"sha": sha, "id": driver_id, "ref": ref}
                provenance["built_image_ids"]["native-baseline" if variant == "baseline" else "native"] = driver_id
            provenance["source_images"] = source_images
        if args.group_commit_abba or args.instance_transition_abba:
            target.run("pull", "-q", GROUP_METRICS_IMAGE, timeout=900)
            provenance["group_metrics_image"] = GROUP_METRICS_IMAGE
        provenance["built_images"] = built
        provenance["hosts"] = {"target": host_facts(target), "driver": host_facts(driver)}
        for name in ("temporal", "mysql", "postgres"):
            target.run("pull", "-q", images[name]["ref"], timeout=900)
        provenance["temporal_version"] = target.run(
            "run", "--rm", "--init", "--name", f"{prefix}-temporal-version", "--network", "none", images["temporal"]["ref"], "--version",
        ).stdout.strip()
        provenance["roadrunner_version"] = driver.run(
            "run", "--rm", "--init", "--name", f"{prefix}-rr-version", "--network", "none", "--entrypoint", "rr", built["rr-worker"], "--version",
        ).stdout.strip()
        # Warm all image roots after the builds and pulls, before measuring either host.
        for name in ("mysql", "postgres", "native"):
            image = built["native"] if name == "native" else images[name]["ref"]
            warm_image(target, image, f"{prefix}-warm-{name}")
        if source_pair:
            warm_image(target, built["native-baseline"], f"{prefix}-warm-native-baseline")
        for name in ("sdk-php-worker", "loadgen"):
            warm_image(driver, built[name], f"{prefix}-warm-{name}")
        provenance["preflight"] = []
        compose_env = {
            "DW_RACE_TEMPORAL_IMAGE": images["temporal"]["ref"],
            "DW_RACE_MYSQL_IMAGE": images["mysql"]["ref"],
            "DW_RACE_POSTGRES_IMAGE": images["postgres"]["ref"],
            "DW_RACE_NATIVE_IMAGE": built["native"],
            "DW_RACE_SDK_PHP_WORKER_IMAGE": built["sdk-php-worker"],
            "DW_RACE_RR_WORKER_IMAGE": built["rr-worker"],
            "DW_RACE_LOADGEN_IMAGE": built["loadgen"],
            "DW_RACE_TARGET_BIND": args.target_bind,
            "DW_RACE_TARGET_ADDRESS": args.target_address,
            "DW_RACE_TEMPORAL_PORT": str(args.temporal_port),
            "DW_RACE_NATIVE_PORT": str(args.native_port),
            "DW_RACE_NATIVE_TOKEN": NATIVE_TOKEN,
            "DW_RACE_STEP_MILLISECONDS": str(step_ms),
        }
        built_refs = set(built.values())
        for race in races:
            for slot, system in enumerate(config["system_order"]):
                record = {"race": race, "slot": slot, "system": system, "reps": [], "warmup": None}
                if args.group_commit_abba:
                    record["variant"] = GROUP_COMMIT_ORDER[slot]
                if args.instance_transition_abba:
                    record["variant"] = INSTANCE_TRANSITIONS_ORDER[slot]
                if source_pair:
                    variant = SOURCE_ORDER[slot]
                    selected = provenance["source_images"][variant]
                    record.update(variant=variant, native_source_sha=selected["sha"],
                                  expected_image_id=selected["id"], native_image=selected["ref"])
                slots.append(record)
                try:
                    run_slot(record, args, config, driver, target, images, built_refs, compose_env, prefix, output, provenance)
                except InstanceTransitionPreflightError as error:
                    raise InstanceTransitionPreflightError(f"{race} slot {slot}: {error}") from error
                except Exception as error:  # noqa: BLE001 - recorded and the next system still runs
                    failures.append(f"{race} slot {slot} {system}: {error}")
                    log(f"{race} slot {slot} {system} failed: {error}")
    except Exception as error:  # noqa: BLE001
        failures.append(str(error))
        log(f"run failed: {error}")

    summary_builder, renderer = summary_handlers(config)
    summary = summary_builder(config, provenance, slots, failures)
    (output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    (output / "summary.md").write_text(renderer(summary))
    log(f"summary written to {output}/summary.json; usable={summary['usable']} publishable={summary['publishable']}")
    return int(bool(failures) or (paired and not summary["usable"]))


def build_php_worker(driver: DockerHost, image: str, sdk_php_dir: Path) -> None:
    worker = HARNESS / "workers/sdk-php"
    if sdk_php_dir == worker:
        driver.run("build", "-q", "-t", image, str(worker), timeout=1800)
    else:
        with tempfile.TemporaryDirectory() as temporary:
            for name in ("Dockerfile", "worker.php"):
                shutil.copyfile(worker / name, Path(temporary) / name)
            for name in ("composer.json", COMPOSER_LOCK):
                shutil.copyfile(sdk_php_dir / name, Path(temporary) / name)
            driver.run("build", "-q", "-t", image, temporary, timeout=1800)


def clean_source_revision(source: Path) -> str:
    revision = command_output(["git", "-C", str(source), "rev-parse", "HEAD"])
    status = subprocess.run(["git", "-C", str(source), "status", "--porcelain"], check=True,
                            text=True, capture_output=True, timeout=60)
    if not re.fullmatch(r"[0-9a-f]{40}", revision or "") or status.stdout:
        raise SystemExit("Native source comparison requires clean exact source checkouts.")
    return revision


def build_native_source(driver: DockerHost, images: dict[str, dict[str, str]], prefix: str,
                        source: Path, sha: str, jobs: int) -> str:
    image = f"{prefix}/native:{sha}"
    errors = dockerfile_pin_errors(source / "Dockerfile.native", images)
    if errors:
        raise RuntimeError("; ".join(errors))
    log(f"building the native Server image from {sha} on the driver")
    driver.run("build", "-q", "--build-arg", f"CARGO_BUILD_JOBS={jobs}", "-f", str(source / "Dockerfile.native"),
               "-t", image, str(source), timeout=5400)
    return image


def copy_native_image(driver: DockerHost, target: DockerHost, image: str) -> None:
    if target.same_engine(driver):
        return
    log("copying the native image to the target")
    save = subprocess.Popen(["docker", "save", image], env=driver.env, stdout=subprocess.PIPE)
    try:
        load = subprocess.run(["docker", "load", "-q"], env=target.env, stdin=save.stdout, text=True,
                              capture_output=True, timeout=1800)
    finally:
        save.stdout.close()
        if save.poll() is None:
            try:
                save.wait(timeout=60)
            except subprocess.TimeoutExpired:
                save.kill()
                save.wait()
    if save.returncode != 0 or load.returncode != 0:
        raise RuntimeError(f"copying the native image to the target failed: {load.stderr.strip()}")


def build_images(driver: DockerHost, target: DockerHost, images: dict[str, dict[str, str]], prefix: str,
                 native_source: Path | None, native_image: str | None, cargo_jobs: int, provenance: dict[str, Any],
                 sdk_php_dir: Path = HARNESS / "workers/sdk-php") -> dict[str, str]:
    """Build the workers and load generator on the driver, and the native image from source."""
    tag = provenance.get("sha", "local")[:12] or "local"
    built = {
        "sdk-php-worker": f"{prefix}/sdk-php-worker:{tag}",
        "rr-worker": f"{prefix}/rr-worker:{tag}",
        "loadgen": f"{prefix}/loadgen:{tag}",
    }
    log("building the worker and load generator images on the driver")
    build_php_worker(driver, built["sdk-php-worker"], sdk_php_dir)
    driver.run("build", "-q", "-t", built["rr-worker"], str(HARNESS / "workers/roadrunner"), timeout=1800)
    driver.run("build", "-q", "-t", built["loadgen"], "-f", str(HARNESS / "loadgen/Dockerfile"), str(REPO_ROOT / "scripts/perf"), timeout=1800)
    if native_source:
        built["native"] = build_native_source(driver, images, prefix, native_source,
                                              provenance.get("native_source_sha", "source")[:12], cargo_jobs)
    else:
        if not re.fullmatch(r"ghcr\.io/durable-workflow/server@sha256:[0-9a-f]{64}", native_image or ""):
            raise RuntimeError("--native-image must be an exact ghcr.io/durable-workflow/server@sha256 digest")
        built["native"] = native_image
        driver.run("pull", "-q", native_image, timeout=900)
    copy_native_image(driver, target, built["native"])
    provenance["built_image_ids"] = {
        name: driver.run("image", "inspect", "--format", "{{.Id}}", ref).stdout.strip() for name, ref in built.items()
    }
    return built


# The probe runs inside Native's network namespace through the SSH Docker
# engine. The fixture token is read on stdin and only crosses container loopback.
GROUP_METRICS_PROBE = """import http.client
import sys

connection = http.client.HTTPConnection("127.0.0.1", 8080, timeout=10)
connection.request("GET", "/api/system/operator-metrics", headers={
    "Authorization": "Bearer " + sys.stdin.read(), "X-Namespace": "default",
    "X-Durable-Workflow-Control-Plane-Version": "2",
})
response = connection.getresponse()
if response.status != 200:
    sys.exit(f"read commit grouping evidence: HTTP {response.status}")
sys.stdout.buffer.write(response.read())
"""


def read_native_metrics(target: DockerHost, compose: Compose, project: str) -> dict[str, Any]:
    native = compose.run("ps", "-q", "native-mysql").stdout.strip()
    if not re.fullmatch(r"[0-9a-f]{12,64}", native):
        raise RuntimeError("expected exactly one running Native service for the grouping probe")
    result = target.run("run", "--rm", "--interactive", "--name", f"{project}-metrics",
                        "--network", f"container:{native}", "--pull", "never", "--read-only",
                        "--cap-drop", "ALL", "--pids-limit", "24", "--memory", "128m",
                        "--entrypoint", "python", GROUP_METRICS_IMAGE, "-I", "-c", GROUP_METRICS_PROBE,
                        input_text=NATIVE_TOKEN, timeout=30)
    return json.loads(result.stdout).get("operator_metrics", {})


def read_group_counts(target: DockerHost, compose: Compose, variant: str, project: str) -> list[int] | None:
    grouped = read_native_metrics(target, compose, project).get("group_commit")
    if (grouped is not None) != (variant == "batch"):
        raise RuntimeError("target did not reflect the selected commit grouping mode")
    if grouped is None:
        return None
    counts = grouped.get("commits_by_members_1_to_4") if isinstance(grouped, dict) else None
    if not valid_group_counts(counts):
        raise RuntimeError("target returned invalid commit grouping counts")
    return counts


def read_instance_counts(target: DockerHost, compose: Compose, variant: str, project: str) -> list[int] | None:
    scoped = read_native_metrics(target, compose, project).get("experimental_instance_transitions")
    if (scoped is not None) != (variant == "scoped"):
        raise RuntimeError("target did not reflect the selected instance transition mode")
    if scoped is None:
        return None
    if not isinstance(scoped, dict) or not all(type(scoped.get(field)) is int and scoped[field] >= 0 for field in INSTANCE_METRICS):
        raise RuntimeError("target returned invalid instance transition counts")
    return [scoped[field] for field in INSTANCE_METRICS]


def group_counts_delta(before: list[int], after: list[int], metric: str = "commit grouping") -> list[int]:
    counts = [end - start for start, end in zip(before, after, strict=True)]
    if any(count < 0 for count in counts):
        raise RuntimeError(f"target {metric} counts decreased during measurement")
    return counts


def run_slot(record: dict[str, Any], args: argparse.Namespace, config: dict[str, Any], driver: DockerHost, target: DockerHost,
             images: dict[str, dict[str, str]], built_refs: set[str], compose_env: dict[str, str],
             prefix: str, output: Path, provenance: dict[str, Any]) -> None:
    race, slot, system = record["race"], record["slot"], record["system"]
    label = f"{race}-{slot}-{system}"
    profile = system
    target_project = f"{prefix}-t{slot}-{race}"[:60]
    driver_project = f"{prefix}-d{slot}-{race}"[:60]
    task_queue = f"race-{race}-{slot}"
    env = {**compose_env, "DW_RACE_TASK_QUEUE": task_queue}
    stand_in = config["local_stand_in"]
    target_files = [TARGET_COMPOSE, *([LOCAL_TARGET_COMPOSE] if stand_in else [])]
    scoped_experiment = config.get("instance_transition_abba", False)
    group_experiment = config.get("group_commit_abba", False)
    if scoped_experiment:
        target_files.append(INSTANCE_TRANSITIONS_COMPOSE)
        env["DW_RACE_INSTANCE_TRANSITIONS"] = "1" if record["variant"] == "scoped" else "0"
    elif config.get("native_source_abba"):
        env["DW_RACE_NATIVE_IMAGE"] = record["native_image"]
    elif group_experiment:
        target_files.append(GROUP_COMMIT_COMPOSE)
        env["DW_RACE_GROUP_COMMIT"] = "1" if record["variant"] == "batch" else "0"
    target_compose = Compose(target, target_project, target_files, env, profile)
    driver_compose = Compose(driver, driver_project, [DRIVER_COMPOSE, *([LOCAL_DRIVER_COMPOSE] if stand_in else [])], env)
    worker_service = "rr-worker" if system == TEMPORAL else "dw-worker"

    for check in (target_compose, driver_compose):
        rendered = check.config()
        image_errors = compose_image_errors(rendered, images, built_refs)
        if image_errors:
            raise RuntimeError("; ".join(image_errors))
    durability = durability_errors(target_compose.config(), profile)
    if durability:
        raise RuntimeError("; ".join(durability))
    if target_compose.volumes():
        raise RuntimeError(f"target project {target_project} already has volumes; every system needs a fresh database")

    wait_for_idle_hosts([
        (target, images["temporal"]["ref"], f"{prefix}-idle-t{slot}-{race}"),
        (driver, compose_env["DW_RACE_LOADGEN_IMAGE"], f"{prefix}-idle-d{slot}-{race}"),
    ], args, label, provenance)

    sampler = f"{prefix}-cpu-t{slot}-{race}"
    sampling = False
    try:
        log(f"{label}: starting the target")
        target_compose.run("up", "-d", "--wait", "--wait-timeout", "300", timeout=600)
        if config.get("native_source_abba"):
            container = target_compose.run("ps", "-q", "native-mysql").stdout.strip()
            if not re.fullmatch(r"[0-9a-f]{12,64}", container):
                raise RuntimeError("expected exactly one running Native service for source verification")
            image_id = target.run("inspect", "--type", "container", "--format", "{{.Image}}", container).stdout.strip()
            if image_id != record["expected_image_id"]:
                raise RuntimeError("running Native container does not match the selected source image")
            record["observed_image_id"] = image_id
        if system == "native-mysql":
            row = target_compose.run("exec", "-T", "mysql", "sh", "-c",
                                     'MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -uroot -N -B -e "SELECT @@innodb_flush_log_at_trx_commit, @@sync_binlog, @@require_secure_transport"').stdout.strip()
            errors = mysql_durability_errors(row)
            if errors:
                raise RuntimeError("; ".join(errors))
        if system == "native-pgsql":
            row = target_compose.run("exec", "-T", "postgres", "psql", "-U", "workflow", "-d", "durable_workflow", "-At", "-c",
                                     "SELECT current_setting('fsync') || '|' || current_setting('synchronous_commit') || '|' || current_setting('full_page_writes')").stdout.strip()
            errors = postgres_durability_errors(row)
            if errors:
                raise RuntimeError("; ".join(errors))
        log(f"{label}: starting {config['workers']} {worker_service} workers")
        driver_compose.run("up", "-d", "--scale", f"{worker_service}={config['workers']}", worker_service, timeout=600)
        # The sampler starts within the workers' existing settle time.
        settle_started = time.monotonic()
        sampling = start_cpu_sampler(target, images["temporal"]["ref"], sampler)
        time.sleep(max(0.0, 5 - (time.monotonic() - settle_started)))
        running = driver_compose.run("ps", "-q", "--status", "running", worker_service).stdout.split()
        if len(running) != config["workers"]:
            raise RuntimeError(f"{len(running)}/{config['workers']} {worker_service} containers are running; see the driver log")

        race_workflows, race_warmup, rep_timeout = race_workload(race, config, args.rep_timeout)

        def batch(name: str, count: int) -> dict[str, Any]:
            command = [
                "run", "--rm", "-T", "--no-deps", "loadgen", "race",
                "--system", "temporal" if system == TEMPORAL else "native",
                "--address", f"{args.target_address}:{args.temporal_port if system == TEMPORAL else args.native_port}",
                "--race", race, "--workflows", str(count), "--task-queue", task_queue,
                "--id-prefix", f"{prefix}-{label}-{name}", "--start-concurrency", str(config["start_concurrency"]),
                "--timeout", str(rep_timeout),
            ]
            result = driver_compose.run(*command, timeout=rep_timeout + 180, check=False)
            (output / "logs" / f"{label}-{name}.stderr").write_text(result.stderr or "")
            try:
                rep = json.loads(result.stdout)
            except json.JSONDecodeError:
                rep = {"ok": False, "errors": [f"load generator exited {result.returncode} without a result"]}
            rep["name"] = name
            (output / "reps" / f"{label}-{name}.json").write_text(json.dumps(rep, indent=2) + "\n")
            return rep

        variant = record.get("variant")
        scoped_arm = scoped_experiment and variant == "scoped"
        if scoped_arm:
            warmup_before = read_instance_counts(target, target_compose, variant, target_project)
        if variant is not None and not scoped_experiment:
            record["idle"] = batch("idle", 1)
            if not record["idle"].get("ok"):
                raise RuntimeError("idle workflow failed: " + "; ".join(record["idle"].get("errors", [])[:3]))
        if race_warmup:
            record["warmup"] = batch("warmup", race_warmup)
            if not record["warmup"].get("ok"):
                raise RuntimeError("warmup failed: " + "; ".join(record["warmup"].get("errors", [])[:3]))
        if scoped_arm:
            warmup_after = read_instance_counts(target, target_compose, variant, target_project)
            assert warmup_before is not None and warmup_after is not None
            delta = group_counts_delta(warmup_before, warmup_after, "instance transition warmup")
            record["warmup_instance_transition_commits"] = dict(zip(INSTANCE_METRICS, delta, strict=True))
            required_metric = INSTANCE_METRICS[0 if race == "five-steps" else 1]
            if record["warmup_instance_transition_commits"][required_metric] == 0:
                raise InstanceTransitionPreflightError(f"untimed workload did not advance {required_metric}; no repetitions started")
        # Exclude warmup and idle samples from measured commit counts.
        if scoped_experiment:
            record["idle_samples"] = []
            for sample in range(1, INSTANCE_IDLE_REPS + 1):
                result = batch(f"idle{sample}", 1)
                if not result.get("ok"):
                    raise RuntimeError("idle workflow failed: " + "; ".join(result.get("errors", [])[:3]))
                record["idle_samples"].append(result["workflow_seconds"]["p95"])
            before = read_instance_counts(target, target_compose, variant, target_project)
        elif group_experiment:
            before = read_group_counts(target, target_compose, variant, target_project)
        else:
            before = None
        mysql_before = reset_mysql_digests(target_compose) if system == "native-mysql" else None
        for rep in range(1, config["reps"] + 1):
            result = batch(f"rep{rep}", race_workflows)
            if system == "native-sqlite":
                result["sqlite_files"] = sqlite_file_state(target_compose)
            record["reps"].append(result)
            log(f"{label} rep {rep}: {'ok' if result.get('ok') else 'FAILED'} race {result.get('race_seconds')} s"
                + (f"; sqlite {result['sqlite_files']}" if "sqlite_files" in result else ""))
            if not result.get("ok"):
                # One failed rep fails the system; later reps would only spend VM time.
                raise RuntimeError(f"rep {rep} failed: " + "; ".join(result.get("errors", [])[:3]))
        if mysql_before is not None:
            record["mysql_statements"] = read_mysql_digests(target_compose, mysql_before)
        if scoped_experiment:
            after = read_instance_counts(target, target_compose, variant, target_project)
            if before is not None and after is not None:
                delta = group_counts_delta(before, after, "instance transition")
                record["instance_transition_commits"] = dict(zip(INSTANCE_METRICS, delta, strict=True))
        elif group_experiment:
            after = read_group_counts(target, target_compose, variant, target_project)
            if before is not None and after is not None:
                record["commits_by_members_1_to_4"] = group_counts_delta(before, after)
    finally:
        if sampling:
            try:
                text, names = collect_cpu_sampler(target, sampler)
                attach_target_cpu(record, text, names, output, label)
            except Exception as error:  # noqa: BLE001 - diagnostics never fail or mask the slot
                log(f"{label}: target CPU samples lost: {error}")
        for compose, side in ((driver_compose, "driver"), (target_compose, "target")):
            logs = compose.run("logs", "--no-color", "--timestamps", check=False, timeout=300)
            (output / "logs" / f"{label}-{side}.log").write_text((logs.stdout or "")[-5_000_000:])
            compose.run("down", "--volumes", "--remove-orphans", "-t", "30", check=False, timeout=600)
        leftover = target_compose.volumes()
        if leftover:
            raise RuntimeError(f"target volumes survived teardown: {', '.join(leftover)}")


# ---------------------------------------------------------------------------
# race (load generator, runs on the driver inside the loadgen image)


def race_result(system: str, race: str, workflows: list[dict[str, Any]], errors: list[str], observation: str) -> dict[str, Any]:
    started = [w for w in workflows if w.get("start_sent") is not None]
    closed = [w for w in workflows if w.get("closed") is not None]
    completed = [w for w in closed if w.get("status") == "completed"]
    durations = [w["closed"] - w["start_sent"] for w in completed]
    starts = [w["start_acked"] - w["start_sent"] for w in started if w.get("start_acked") is not None]
    first = min((w["start_sent"] for w in started), default=None)
    last = max((w["closed"] for w in closed), default=None)
    ok = not errors and len(completed) == len(workflows) and bool(workflows)
    if len(completed) != len(workflows):
        errors = [*errors, f"{len(completed)}/{len(workflows)} workflows completed"]
    return {
        "ok": ok,
        "system": system,
        "race": race,
        "workflow_type": RACES[race],
        "workflows": len(workflows),
        "completed": len(completed),
        "errors": errors[:50],
        "observation": observation,
        "first_start_sent_at": first,
        "last_close_observed_at": last,
        "race_seconds": round(last - first, 6) if ok and first is not None and last is not None else None,
        "workflow_seconds": stats(durations),
        "start_seconds": stats(starts),
    }


def native_race(args: argparse.Namespace) -> dict[str, Any]:
    # Plain HTTP by design: the target publishes this port only on its private
    # VPC address, which holds only the target and the driver, and the payloads
    # are synthetic.
    base = f"http://{args.address}"  # NOSONAR
    headers = auth_headers(NATIVE_TOKEN, "default")
    workflow_type = RACES[args.race]
    workflows = [{"id": f"{args.id_prefix}-{index:05d}"} for index in range(args.workflows)]
    errors: list[str] = []
    lock = threading.Lock()
    starts = threading.Semaphore(args.start_concurrency)
    deadline = time.monotonic() + args.timeout

    def error(message: str) -> None:
        with lock:
            errors.append(message)

    def one(item: dict[str, Any]) -> None:
        # As on the Temporal side: the start is bounded by the shared pool,
        # and the close wait is not.
        with starts:
            item["start_sent"] = time.time()
            try:
                status, body = http_json("POST", f"{base}/api/workflows", headers,
                                         {"workflow_id": item["id"], "workflow_type": workflow_type, "task_queue": args.task_queue})
            except Exception as failure:  # noqa: BLE001
                status, body = 0, {"exception": repr(failure)}
            if status not in (200, 201):
                error(f"start {item['id']}: HTTP {status} {json.dumps(body)[:300]}")
                return
            item["start_acked"] = time.time()
        try:
            run_id = body.get("run_id") or native_run_id(base, headers, item["id"])
            item["status"] = native_wait_for_close(base, headers, item["id"], str(run_id), deadline)
        except Exception as failure:  # noqa: BLE001
            error(f"{item['id']}: {failure}"[:400])
            return
        if item["status"] is None:
            return
        item["closed"] = time.time()
        if item["status"] != "completed":
            error(f"{item['id']} closed as {item['status']}")

    with ThreadPoolExecutor(max_workers=max(1, len(workflows))) as pool:
        for future in [pool.submit(one, item) for item in workflows]:
            future.result()
    still_open = sum(1 for item in workflows if item.get("start_acked") is not None and item.get("closed") is None)
    if still_open:
        errors.append(f"{still_open} workflows were still running after {args.timeout}s")
    return race_result("native", args.race, workflows, errors, NATIVE_CLOSE_OBSERVATION)


def native_run_id(base: str, headers: dict[str, str], workflow_id: str) -> str:
    status, body = http_json("GET", f"{base}/api/workflows/{workflow_id}", headers)
    if status != 200 or not body.get("run_id"):
        raise RuntimeError(f"describe after start: HTTP {status} {json.dumps(body)[:300]}")
    return str(body["run_id"])


def native_wait_for_close(base: str, headers: dict[str, str], workflow_id: str, run_id: str, deadline: float) -> str | None:
    """Follow one run's history long poll to its terminal event.

    Returns the terminal status, or None if the deadline passed first. Each
    request waits on the server until the run's history grows past the
    sequence already read, so a five-step workflow costs one request per
    history commit rather than a share of a fleet-wide list every 50 ms.
    """
    after = 0
    while time.monotonic() < deadline:
        token = base64.b64encode(str(after).encode()).decode()
        query = urllib.parse.urlencode({"wait_new_event": 1, "page_size": 1000, "next_page_token": token})
        status, body = http_json("GET", f"{base}/api/workflows/{workflow_id}/runs/{run_id}/history?{query}", headers,
                                 timeout_seconds=NATIVE_HISTORY_POLL_SECONDS)
        if status != 200:
            raise RuntimeError(f"history long poll: HTTP {status} {json.dumps(body)[:300]}")
        for event in body.get("events") or []:
            after = max(after, int(event["sequence"]))
            terminal = NATIVE_TERMINAL_EVENTS.get(str(event.get("event_type")))
            if terminal:
                return terminal
    return None


def temporal_race(args: argparse.Namespace) -> dict[str, Any]:
    import asyncio

    from temporalio.client import Client  # locked in scripts/perf/uv.lock

    async def main() -> dict[str, Any]:
        client = await Client.connect(args.address, namespace="default")
        semaphore = asyncio.Semaphore(args.start_concurrency)
        workflows = [{"id": f"{args.id_prefix}-{index:05d}"} for index in range(args.workflows)]
        errors: list[str] = []

        async def one(item: dict[str, Any]) -> None:
            async with semaphore:
                item["start_sent"] = time.time()
                try:
                    handle = await client.start_workflow(RACES[args.race], id=item["id"], task_queue=args.task_queue)
                except Exception as error:  # noqa: BLE001
                    errors.append(f"start {item['id']}: {error!r}"[:400])
                    return
                item["start_acked"] = time.time()
            try:
                result = await handle.result()
            except Exception as error:  # noqa: BLE001
                item["closed"] = time.time()
                item["status"] = "failed"
                errors.append(f"{item['id']}: {error!r}"[:400])
                return
            item["closed"] = time.time()
            item["status"] = "completed" if result == 10 else f"unexpected result {result!r}"

        try:
            await asyncio.wait_for(asyncio.gather(*(one(item) for item in workflows)), timeout=args.timeout)
        except asyncio.TimeoutError:
            errors.append(f"workflows were still running after {args.timeout}s")
        return race_result("temporal", args.race, workflows, errors, "close-event long poll (WorkflowHandle.result)")

    return asyncio.run(main())


def race_command(args: argparse.Namespace) -> int:
    if args.race not in RACES:
        raise SystemExit(f"--race must be one of {', '.join(RACES)}")
    result = temporal_race(args) if args.system == "temporal" else native_race(args)
    print(json.dumps(result), flush=True)
    sys.stderr.flush()
    # A timed-out batch can leave the Temporal client's long polls open, and
    # they would hold the interpreter at exit. The result is already written.
    os._exit(0 if result["ok"] else 1)


# ---------------------------------------------------------------------------
# check and summarize


def check_command(args: argparse.Namespace) -> int:
    if args.variant_source:
        if not args.experiment:
            print("--variant-source needs --experiment.", file=sys.stderr)
            return 2
        errors = variant_switch_errors(Path(args.variant_source), args.experiment)
        for error in errors:
            print(f"Variant source preflight refused: {error}", file=sys.stderr)
        if errors:
            return 2
        name, _ = VARIANT_SWITCHES[args.experiment]
        readers = ", ".join(variant_switch_readers(Path(args.variant_source), name))
        print(f"Variant source preflight passed: {name} is read by {readers}.")
        return 0
    if args.instance_worker:
        try:
            version = verify_instance_worker(php_worker_directory(paired=True) / COMPOSER_LOCK,
                                             php_worker_directory(paired=False) / "worker.php")
        except (OSError, ValueError, KeyError, TypeError) as error:
            print(f"Instance-transition worker preflight refused: {error}", file=sys.stderr)
            return 2
        print(f"Instance-transition worker preflight passed: published PHP SDK {version}, remote v2 and local activities.")
        return 0
    images = load_images_lock()
    errors = [error for dockerfile in HARNESS_DOCKERFILES for error in dockerfile_pin_errors(REPO_ROOT / dockerfile, images)]
    for error in errors:
        print(error, file=sys.stderr)
    if not errors:
        print(f"{len(images)} locked images; every harness Dockerfile base is pinned by a locked digest.")
    return 1 if errors else 0


def summarize_command(args: argparse.Namespace) -> int:
    output = Path(args.output)
    previous = json.loads((output / "summary.json").read_text())
    slots = []
    for race in previous["config"]["races"]:
        for slot, system in enumerate(previous["config"]["system_order"]):
            label = f"{race}-{slot}-{system}"
            reps = [json.loads(path.read_text()) for path in sorted((output / "reps").glob(f"{label}-rep*.json"))]
            slots.append({"race": race, "slot": slot, "system": system, "reps": reps, "warmup": None})
    grouped = previous["config"].get("group_commit_abba", False)
    scoped = previous["config"].get("instance_transition_abba", False)
    source_pair = previous["config"].get("native_source_abba", False)
    original_slots = {
        (race, slot["slot"]): slot
        for race, result in previous["races"].items()
        for slot in result["slots"]
    }
    for slot in slots:
        original = original_slots.get((slot["race"], slot["slot"]), {})
        if "mysql_statements" in original:
            slot["mysql_statements"] = original["mysql_statements"]
    if grouped or scoped or source_pair:
        for slot in slots:
            order = SOURCE_ORDER if source_pair else (INSTANCE_TRANSITIONS_ORDER if scoped else GROUP_COMMIT_ORDER)
            slot["variant"] = order[slot["slot"]]
            original = original_slots.get((slot["race"], slot["slot"]), {})
            for field in ("idle", "commits_by_members_1_to_4", "idle_samples", "instance_transition_commits",
                          "native_source_sha", "expected_image_id", "observed_image_id", "native_image"):
                if field in original:
                    slot[field] = original[field]
    builder, renderer = summary_handlers(previous["config"])
    summary = builder(previous["config"], previous["provenance"], slots, previous["failures"])
    (output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    (output / "summary.md").write_text(renderer(summary))
    return 0


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)

    run = commands.add_parser("run", help="run the races and write summary.json")
    run.add_argument("--output", required=True)
    run.add_argument("--races", default=",".join(DEFAULT_RACES))
    run.add_argument("--backends", default=",".join(BACKENDS))
    run.add_argument("--workflows", default="200")
    run.add_argument("--reps", default="5")
    run.add_argument("--workers", default="6")
    run.add_argument("--step-ms", default="20")
    run.add_argument("--warmup-workflows", default="20")
    run.add_argument("--start-concurrency", type=int, default=DEFAULT_START_CONCURRENCY)
    run.add_argument("--drift-threshold", type=float, default=DEFAULT_DRIFT_THRESHOLD)
    run.add_argument("--idle-cpu-threshold", type=float, default=DEFAULT_IDLE_CPU_THRESHOLD)
    run.add_argument("--idle-seconds", type=int, default=5)
    run.add_argument("--idle-wait-seconds", type=int, default=DEFAULT_IDLE_WAIT_SECONDS, help="maximum idle wait per system slot")
    run.add_argument("--allow-busy-hosts", action="store_true", help="record but do not enforce the idle check (local stand-in only)")
    run.add_argument("--guest-process-diagnostics", action="store_true", help="sample process CPU on dedicated benchmark guests")
    run.add_argument("--local-stand-in", action="store_true", help="apply the local-*.compose.yml container limits; never publishable")
    run.add_argument("--target-docker-host", default=None, help="DOCKER_HOST for the target, e.g. ssh://perf@10.0.0.2")
    run.add_argument("--driver-docker-host", default=None)
    run.add_argument("--target-bind", required=True, help="address the target publishes its port on")
    run.add_argument("--target-address", required=True, help="address the driver reaches the target at")
    run.add_argument("--temporal-port", type=int, default=7233)
    run.add_argument("--native-port", type=int, default=8080)
    run.add_argument("--native-source", default=None, help="Server checkout to build Dockerfile.native from")
    run.add_argument("--native-image", default=None, help="exact ghcr.io/durable-workflow/server@sha256 image instead of a source build")
    run.add_argument("--cargo-build-jobs", type=int, default=4)
    paired = run.add_mutually_exclusive_group()
    paired.add_argument("--group-commit-abba", action="store_true", help="run the separate Native MySQL commit batching experiment")
    paired.add_argument("--instance-transition-abba", action="store_true", help="compare instance-scoped and exclusive Native MySQL transitions")
    paired.add_argument("--baseline-native-source", help="exact second checkout for manual Native source A/B/B/A")
    run.add_argument("--project-prefix", default="dw-race")
    run.add_argument("--image-prefix", default="dw-race")
    run.add_argument("--run-id", default=None)
    run.add_argument("--rep-timeout", type=int, default=300)
    run.add_argument("--target-plan", default="")
    run.add_argument("--driver-plan", default="")
    run.add_argument("--region", default="")
    run.set_defaults(handler=run_command)

    race = commands.add_parser("race", help="load generator: one batch of workflows")
    race.add_argument("--system", choices=("temporal", "native"), required=True)
    race.add_argument("--address", required=True)
    race.add_argument("--race", required=True)
    race.add_argument("--workflows", type=int, required=True)
    race.add_argument("--task-queue", required=True)
    race.add_argument("--id-prefix", required=True)
    race.add_argument("--start-concurrency", type=int, default=DEFAULT_START_CONCURRENCY)
    race.add_argument("--timeout", type=int, default=900)
    race.set_defaults(handler=race_command)

    check = commands.add_parser("check", help="verify pins without starting anything")
    check.add_argument("--instance-worker", action="store_true", help="verify the selected paired PHP worker before provisioning")
    check.add_argument("--variant-source", default=None, help="Native checkout a paired experiment would build")
    check.add_argument("--experiment", choices=tuple(VARIANT_SWITCHES), default=None,
                       help="the paired experiment whose environment switch --variant-source must read")
    check.set_defaults(handler=check_command)

    summarize = commands.add_parser("summarize", help="rebuild the summary from rep files")
    summarize.add_argument("--output", required=True)
    summarize.set_defaults(handler=summarize_command)
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    handler: Callable[[argparse.Namespace], int] = args.handler
    return handler(args)


if __name__ == "__main__":
    sys.exit(main())
