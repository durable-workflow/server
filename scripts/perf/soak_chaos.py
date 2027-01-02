#!/usr/bin/env python3
"""Multi-shape soak & chaos harness for Durable Workflow Server (omes-style).

Continuously drives five diverse workflow shapes over the plain HTTP worker
protocol against any live Native Server while injecting
worker token-rotation churn, duplicate/conflicting HTTP retries, and optional
server-restart chaos. After draining, audits every run's durable history for:

  - 100% liveness (no stuck workflows after chaos stops and workers recover);
  - strictly contiguous history sequences 1..=N across every run and child;
  - at-most-once settlement per activity_attempt_id;
  - exactly one terminal event per closed run;
  - abandoned activities completing after cooperative WorkflowCancelled while
    ordinary activities are cancelled;
  - single-winner command_id consistency across keyed signal duplicates and
    conflicting-intent probes;
  - final /api/health and /api/ready readiness.

Standard library only.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import subprocess
import sys
import threading
import time
import urllib.parse
from collections.abc import Callable
from dataclasses import dataclass, field
from functools import partial
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from perf_common import http_json, percentile  # noqa: E402

PROTOCOL_VERSION = "1.20"
CONTROL_PLANE_VERSION = "2"
AVRO_HEADER = bytes([0xC3, 0x01, 0xE2, 0xA3, 0x3D, 0xFF, 0x55, 0x80, 0x22, 0x37])

TERMINAL_EVENTS = frozenset({
    "WorkflowCompleted",
    "WorkflowFailed",
    "WorkflowCancelled",
    "WorkflowTerminated",
    "WorkflowContinuedAsNew",
})

# Runs of this kind wait in the same queue for a worker that only comes when the
# launches are over.
ABSENT_SHAPE = "absent"
ABSENT_WORKER = "soak-absent-worker"

# How long a workflow task may take to reach a worker. If a replica is killed while
# it hands the task out, the run waits for the end of the lease.
WORKFLOW_TASK_SECONDS = 90.0

# Half of the polls that get a task, and half of the completions, have to be
# answered within this. The median was 0.1 to 0.2 seconds on the release
# machine, so only a Server that got much slower fails.
MEDIAN_ANSWER_SECONDS = 1.0

ALL_SHAPES = (
    "fanout",
    "timer-signal",
    "continue-chain",
    "child-tree",
    "cancel-abandon",
    "update-race",
)

CONTAINER_REFERENCE = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}")
TRACE_FILENAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}\.trace")
MEMORY_VALUE = re.compile(r"(\d+(?:\.\d+)?)\s*([KMGTP]?i?B)", re.IGNORECASE)
OUTPUT_DIRECTORY = Path(__file__).resolve().parents[2] / "build" / "perf"
TRACE_DIRECTORY = Path(__file__).resolve().parents[2] / "build" / "soak-chaos"


class _DeterministicRng:
    """Tiny xorshift64* PRNG for deterministic workload & chaos scheduling."""

    def __init__(self, seed: int) -> None:
        self._state = (seed & 0xFFFFFFFFFFFFFFFF) or 0x9E3779B97F4A7C15

    def next_u64(self) -> int:
        x = self._state
        x ^= (x >> 12) & 0xFFFFFFFFFFFFFFFF
        x ^= (x << 25) & 0xFFFFFFFFFFFFFFFF
        x ^= (x >> 27) & 0xFFFFFFFFFFFFFFFF
        self._state = x
        return (x * 0x2545F4914F6CDD1D) & 0xFFFFFFFFFFFFFFFF

    def unit_float(self) -> float:
        return (self.next_u64() >> 11) / float(1 << 53)

    def pick(self, items: list[str] | tuple[str, ...]) -> str:
        return items[self.next_u64() % len(items)]


def container_reference(value: str) -> str:
    """Accepts only a Docker container ID or name, never an option or shell expression."""
    if not CONTAINER_REFERENCE.fullmatch(value):
        raise argparse.ArgumentTypeError("expected a Docker container ID or name")
    return value


def parse_docker_memory_mb(raw: str) -> float | None:
    """Parses the leading usage value from `docker stats --format '{{.MemUsage}}'` in MiB."""
    head = raw.split("/", 1)[0].strip()
    match = MEMORY_VALUE.fullmatch(head)
    if not match:
        return None
    amount = float(match.group(1))
    unit = match.group(2).lower()
    factors = {
        "b": 1.0 / (1024.0 * 1024.0),
        "kb": 1000.0 / (1024.0 * 1024.0),
        "kib": 1.0 / 1024.0,
        "mb": 1_000_000.0 / (1024.0 * 1024.0),
        "mib": 1.0,
        "gb": 1_000_000_000.0 / (1024.0 * 1024.0),
        "gib": 1024.0,
        "tb": 1_000_000_000_000.0 / (1024.0 * 1024.0),
        "tib": 1024.0 * 1024.0,
    }
    factor = factors.get(unit)
    return round(amount * factor, 2) if factor is not None else None


def sample_container_memory_mb(container: str) -> float | None:
    """Samples one validated Docker container's current memory usage in MiB without a shell."""
    match = CONTAINER_REFERENCE.fullmatch(container)
    if not match:
        raise ValueError("invalid container reference")
    proc = subprocess.run(
        ["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", "--", match.group(0)],
        capture_output=True,
        text=True,
        check=False,
        timeout=15,
    )
    if proc.returncode != 0:
        return None
    line = (proc.stdout or "").strip().splitlines()
    return parse_docker_memory_mb(line[0]) if line else None


def restart_server_container(container: str) -> None:
    """Hard-kills (SIGKILL) and restarts a validated Docker container without a shell."""
    match = CONTAINER_REFERENCE.fullmatch(container)
    if not match:
        raise ValueError("invalid container reference")
    ref = match.group(0)
    subprocess.run(["docker", "kill", "-s", "SIGKILL", "--", ref], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False, timeout=20)
    subprocess.run(["docker", "start", "--", ref], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False, timeout=30)


# ---------------------------------------------------------------------------
# Minimal Avro Value single-object codec (matches formal/DurableWorkflow/Codec)
# ---------------------------------------------------------------------------

def _write_zigzag(n: int) -> bytes:
    u = ((n << 1) ^ (n >> 63)) & 0xFFFFFFFFFFFFFFFF
    out = bytearray()
    while u >= 0x80:
        out.append((u & 0x7F) | 0x80)
        u >>= 7
    out.append(u)
    return bytes(out)


def _read_zigzag(buf: bytes, pos: int) -> tuple[int, int]:
    shift = 0
    u = 0
    for _ in range(10):
        b = buf[pos]
        pos += 1
        u |= (b & 0x7F) << shift
        if b < 0x80:
            u &= 0xFFFFFFFFFFFFFFFF
            n = (u >> 1) ^ -(u & 1)
            return n, pos
        shift += 7
    raise ValueError("varint exceeds 10 bytes")


def avro_write_datum(val: Any) -> bytes:
    if val is None:
        return _write_zigzag(0)
    if isinstance(val, bool):
        return _write_zigzag(1) + bytes([1 if val else 0])
    if isinstance(val, int):
        return _write_zigzag(2) + _write_zigzag(val)
    if isinstance(val, str):
        raw = val.encode("utf-8")
        return _write_zigzag(5) + _write_zigzag(len(raw)) + raw
    if isinstance(val, (list, tuple)):
        if not val:
            return _write_zigzag(6) + _write_zigzag(0)
        body = b"".join(avro_write_datum(item) for item in val)
        return _write_zigzag(6) + _write_zigzag(len(val)) + body + _write_zigzag(0)
    if isinstance(val, dict):
        if not val:
            return _write_zigzag(7) + _write_zigzag(0)
        parts = []
        for k, v in val.items():
            kb = str(k).encode("utf-8")
            parts.append(_write_zigzag(len(kb)) + kb + avro_write_datum(v))
        return _write_zigzag(7) + _write_zigzag(len(val)) + b"".join(parts) + _write_zigzag(0)
    raise TypeError(f"unsupported Avro Value type: {type(val).__name__}")


def avro_encode(val: Any) -> str:
    return base64.b64encode(AVRO_HEADER + avro_write_datum(val)).decode("ascii")


def avro_envelope(val: Any) -> dict[str, Any]:
    return {"codec": "avro", "blob": avro_encode(val)}


def _avro_read_array(buf: bytes, pos: int) -> tuple[list[Any], int]:
    items: list[Any] = []
    while True:
        count, pos = _read_zigzag(buf, pos)
        if count == 0:
            return items, pos
        for _ in range(count):
            item, pos = _avro_read_datum(buf, pos)
            items.append(item)


def _avro_read_map(buf: bytes, pos: int) -> tuple[dict[str, Any], int]:
    entries: dict[str, Any] = {}
    while True:
        count, pos = _read_zigzag(buf, pos)
        if count == 0:
            return entries, pos
        for _ in range(count):
            klen, pos = _read_zigzag(buf, pos)
            key = buf[pos : pos + klen].decode("utf-8")
            pos += klen
            val, pos = _avro_read_datum(buf, pos)
            entries[key] = val


def _avro_read_datum(buf: bytes, pos: int) -> tuple[Any, int]:
    tag, pos = _read_zigzag(buf, pos)
    if tag == 0:
        return None, pos
    if tag == 1:
        return buf[pos] != 0, pos + 1
    if tag == 2:
        return _read_zigzag(buf, pos)
    if tag == 5:
        length, pos = _read_zigzag(buf, pos)
        return buf[pos : pos + length].decode("utf-8"), pos + length
    if tag == 6:
        return _avro_read_array(buf, pos)
    if tag == 7:
        return _avro_read_map(buf, pos)
    raise ValueError(f"unsupported Avro Value tag {tag}")


def avro_decode(blob: str) -> Any:
    raw = base64.b64decode(blob)
    if not raw.startswith(AVRO_HEADER):
        raise ValueError("invalid Avro single-object header")
    val, end = _avro_read_datum(raw, len(AVRO_HEADER))
    if end != len(raw):
        raise ValueError("trailing bytes in Avro frame")
    return val


# ---------------------------------------------------------------------------
# Pure invariant checker (unit-tested independently in soak_chaos_test.py)
# ---------------------------------------------------------------------------

def _audit_sequences(prefix: str, events: list[dict[str, Any]]) -> list[str]:
    for idx, event in enumerate(events):
        expected_seq = idx + 1
        actual_seq = event.get("sequence")
        if actual_seq != expected_seq:
            return [
                f"{prefix}: non-contiguous sequence at index {idx} "
                f"(expected {expected_seq}, got {actual_seq})"
            ]
    return []


def _audit_activity_settlements(prefix: str, events: list[dict[str, Any]]) -> list[str]:
    violations: list[str] = []
    settled_attempts: set[str] = set()
    for event in events:
        etype = event.get("event_type")
        if etype not in ("ActivityCompleted", "ActivityFailed"):
            continue
        attempt_id = (event.get("payload") or {}).get("activity_attempt_id")
        if not attempt_id:
            continue
        if attempt_id in settled_attempts:
            violations.append(f"{prefix}: duplicate settlement for attempt {attempt_id} ({etype})")
        settled_attempts.add(attempt_id)
    return violations


def _audit_abandoned_post_cancel(prefix: str, events: list[dict[str, Any]], cancel_idx: int) -> list[str]:
    violations: list[str] = []
    abandoned_completed = [
        idx for idx, e in enumerate(events) if e.get("event_type") == "ActivityCompleted" and idx > cancel_idx
    ]
    ordinary_cancelled = [e for e in events if e.get("event_type") == "ActivityCancelled"]
    if not abandoned_completed:
        violations.append(f"{prefix}: missing post-WorkflowCancelled ActivityCompleted for abandoned activity")
    if not ordinary_cancelled:
        violations.append(f"{prefix}: missing ActivityCancelled for ordinary activity")
    return violations


def _record_unique_update(seen: set[str], uid: str, label: str, prefix: str, violations: list[str]) -> None:
    if uid in seen:
        violations.append(f"{prefix}: duplicate {label} for {uid}")
    seen.add(uid)


def _audit_updates(
    prefix: str, events: list[dict[str, Any]], *, min_applied: int = 0
) -> list[str]:
    violations: list[str] = []
    accepted: set[str] = set()
    applied: set[str] = set()
    for event in events:
        etype = event.get("event_type")
        uid = (event.get("payload") or {}).get("update_id")
        if not uid:
            continue
        if etype == "UpdateAccepted":
            _record_unique_update(accepted, uid, "UpdateAccepted", prefix, violations)
        elif etype == "UpdateApplied":
            _record_unique_update(applied, uid, "UpdateApplied", prefix, violations)
    if min_applied > 0 and len(applied) < min_applied:
        violations.append(f"{prefix}: expected at least {min_applied} UpdateApplied events, found {len(applied)}")
    if not applied.issubset(accepted):
        violations.append(f"{prefix}: UpdateApplied without matching UpdateAccepted: {sorted(applied - accepted)}")
    return violations


def audit_run_history(
    workflow_id: str,
    run_id: str,
    events: list[dict[str, Any]],
    *,
    expected_terminal: str | None = None,
    expect_abandoned_post_cancel: bool = False,
    min_updates_applied: int = 0,
) -> list[str]:
    """Audits one durable run history and returns a list of violation strings."""
    prefix = f"{workflow_id}/{run_id}"
    if not events:
        return [f"{prefix}: empty history"]

    violations = _audit_sequences(prefix, events)
    violations.extend(_audit_activity_settlements(prefix, events))
    violations.extend(_audit_updates(prefix, events, min_applied=min_updates_applied))

    terminals = [
        (idx, e.get("event_type")) for idx, e in enumerate(events) if e.get("event_type") in TERMINAL_EVENTS
    ]
    if len(terminals) != 1:
        violations.append(f"{prefix}: expected exactly 1 terminal event, found {terminals}")
        return violations

    term_idx, term_type = terminals[0]
    if expected_terminal is not None and term_type != expected_terminal:
        violations.append(f"{prefix}: expected terminal {expected_terminal}, got {term_type}")
    if not expect_abandoned_post_cancel and term_idx != len(events) - 1:
        trailing = [e.get("event_type") for e in events[term_idx + 1 :]]
        violations.append(f"{prefix}: unexpected events after terminal {term_type}: {trailing}")
    if expect_abandoned_post_cancel:
        violations.extend(_audit_abandoned_post_cancel(prefix, events, term_idx))
    return violations


# ---------------------------------------------------------------------------
# Live HTTP client + soak/chaos runner
# ---------------------------------------------------------------------------

@dataclass
class RunRecord:
    workflow_id: str
    shape: str
    initial_run_id: str
    expected_status: str


@dataclass
class SoakMetrics:
    lock: threading.Lock = field(default_factory=threading.Lock)
    started_by_shape: dict[str, int] = field(default_factory=dict)
    completed_by_shape: dict[str, int] = field(default_factory=dict)
    answer_times: dict[str, list[float]] = field(default_factory=lambda: {"poll": [], "completion": []})
    worker_rotations: int = 0
    duplicate_probes: int = 0
    conflict_probes: int = 0
    server_restarts: int = 0
    unexpected_5xx: list[str] = field(default_factory=list)
    registration_errors: list[str] = field(default_factory=list)
    receipt_violations: list[str] = field(default_factory=list)
    peak_memory_mb: dict[str, float] = field(default_factory=dict)
    in_restart_window: bool = False

    def record_5xx(self, label: str, status: int, body: Any) -> None:
        with self.lock:
            if not self.in_restart_window:
                self.unexpected_5xx.append(f"{label}: HTTP {status}: {str(body)[:240]}")

    def record_answer(self, path: str, body: Any, seconds: float) -> None:
        if path.endswith("/complete"):
            kind = "completion"
        elif path.endswith("/poll") and isinstance(body, dict) and body.get("task"):
            kind = "poll"
        else:
            return
        with self.lock:
            self.answer_times[kind].append(seconds)

    def slow_answers(self) -> list[str]:
        medians = {kind: percentile(times, 0.50) for kind, times in self.answer_times.items()}
        return [
            f"half of the {kind}s took {median:.2f} s or longer, and {MEDIAN_ANSWER_SECONDS:.2f} s is the limit"
            for kind, median in medians.items()
            if median is not None and median > MEDIAN_ANSWER_SECONDS
        ]

    def record_memory_mb(self, container: str, mem_mb: float) -> None:
        with self.lock:
            prev = self.peak_memory_mb.get(container, 0.0)
            if mem_mb > prev:
                self.peak_memory_mb[container] = mem_mb


class ServerClient:
    def __init__(
        self,
        base_url: str | list[str] | tuple[str, ...],
        token: str,
        namespace: str,
        metrics: SoakMetrics,
    ) -> None:
        if isinstance(base_url, str):
            urls = [u.strip().rstrip("/") for u in base_url.split(",") if u.strip()]
        else:
            urls = [str(u).strip().rstrip("/") for u in base_url if str(u).strip()]
        if not urls:
            raise ValueError("at least one server base URL is required")
        self.base_urls = tuple(urls)
        self.base_url = self.base_urls[0]
        self.token = token
        self.namespace = namespace
        self.metrics = metrics
        self._rr_lock = threading.Lock()
        self._rr_idx = 0

    def _next_replica_order(self) -> list[str]:
        if len(self.base_urls) == 1:
            return [self.base_urls[0]]
        with self._rr_lock:
            start = self._rr_idx % len(self.base_urls)
            self._rr_idx += 1
        return list(self.base_urls[start:] + self.base_urls[:start])

    def _headers(self, worker: bool) -> dict[str, str]:
        h = {
            "Authorization": f"Bearer {self.token}",
            "X-Namespace": self.namespace,
        }
        if worker:
            h["X-Durable-Workflow-Protocol-Version"] = PROTOCOL_VERSION
        else:
            h["X-Durable-Workflow-Control-Plane-Version"] = CONTROL_PLANE_VERSION
        return h

    def call_url(
        self,
        base_url: str,
        method: str,
        path: str,
        payload: dict[str, Any] | None = None,
        *,
        worker: bool = False,
        timeout: float = 15.0,
    ) -> tuple[int, Any]:
        url = f"{base_url.rstrip('/')}{path}"
        LAST_REQUEST.began = time.monotonic()
        try:
            status, body = http_json(method, url, self._headers(worker), payload, timeout_seconds=timeout)
            if status == 200:
                self.metrics.record_answer(path, body, time.monotonic() - LAST_REQUEST.began)
            if status >= 500:
                self.metrics.record_5xx(f"{method} {path} ({base_url})", status, body)
            return status, body
        except Exception as exc:  # noqa: BLE001
            return 0, {"error": str(exc)}
        finally:
            LAST_REQUEST.ended = time.monotonic()

    def call(
        self,
        method: str,
        path: str,
        payload: dict[str, Any] | None = None,
        *,
        worker: bool = False,
        timeout: float = 15.0,
        unanswered: Callable[[], None] | None = None,
    ) -> tuple[int, Any]:
        """Asks the next replica if one gives no usable answer, and then calls `unanswered`."""
        last_status, last_body = 0, {}
        for base in self._next_replica_order():
            last_status, last_body = self.call_url(
                base, method, path, payload, worker=worker, timeout=timeout
            )
            if unanswered is not None and last_status in TRANSIENT_HTTP_STATUSES:
                unanswered()
            if last_status not in (0, 502, 503, 504):
                return last_status, last_body
        return last_status, last_body


class _LastRequest(threading.local):
    """When this thread's last request began and ended."""

    began = ended = 0.0


LAST_REQUEST = _LastRequest()


TRANSIENT_HTTP_STATUSES = frozenset({0, 500, 502, 503, 504})
CLOSED_RUN_REASONS = frozenset(
    {
        "workflow_not_active",
        "run_closed",
        "run_cancelled",
        "run_terminated",
        "run_completed",
        "run_failed",
        "rejected_not_active",
        "workflow_already_closed",
        "workflow_cancelled",
        "activity_cancelled",
        "task_cancelled",
    }
)
ROTATED_REFUSAL_REASONS = frozenset(
    {
        "task_not_leased",
        "lease_owner_mismatch",
        "stale_attempt",
        "stale_task",
        "attempt_closed",
        "activity_not_running",
        "workflow_task_attempt_mismatch",
    }
)
CLAIM_CUT_FENCE_REASONS = frozenset({"condition_wait_ended"})


def _classify_receipt_outcome(
    kind: str,
    status: int,
    body: Any,
    first_id: str | None,
) -> tuple[str, str | None, bool]:
    """Classifies a live HTTP keyed-command response for Lean Receipts.step replay."""
    body_dict = body if isinstance(body, dict) else {}
    reason = str(body_dict.get("reason") or "")
    if status in (200, 201, 202):
        id_field = "update_id" if kind == "update" else "command_id"
        obs_id = str(body_dict.get(id_field) or "")
        if first_id is None:
            return "accepted", (obs_id or "<accepted>"), False
        if obs_id and obs_id == first_id:
            return "retained", first_id, False
        # Distinct ID on a duplicate key is a real protocol violation; emit
        # "accepted" so Lean Receipts.step flags the mismatch against "retained".
        return "accepted", first_id, False
    if status == 409 and reason == "request_id_conflict":
        return "conflict", first_id, False
    if status == 409 and reason in CLOSED_RUN_REASONS:
        return "rejected", first_id, True
    return f"http_{status}_{reason or 'error'}", first_id, False


def _classify_lease_outcome(action: str, status: int, body: Any) -> tuple[str, str]:
    """Classifies a live HTTP lease action response for Lean Lease.step replay."""
    body_dict = body if isinstance(body, dict) else {}
    reason = str(body_dict.get("reason") or "")
    if action == "heartbeat":
        ok = status in (200, 201) and body_dict.get("heartbeat_recorded") is not False
    else:
        ok = status in (200, 201) and body_dict.get("recorded") is not False
    # Server activity_heartbeats.rs: a cooperatively cancelled ordinary attempt
    # reports cancel_requested=true with reason=attempt_closed before run close.
    if not ok and body_dict.get("cancel_requested") is True and reason == "attempt_closed":
        reason = "activity_cancelled"
    return ("accepted" if ok else "refused"), reason


@dataclass
class _LeaseTaskTrace:
    kind: str
    abandon: bool
    events: list[tuple[str, str, int, str, str, bool]] = field(default_factory=list)
    # Each event tuple: (op, worker_id, attempt_num, outcome, reason, token_rotated)
    ended: list[float] = field(default_factory=list)
    # When the answer of each event had arrived

    def add(self, event: tuple[str, str, int, str, str, bool], request: _LastRequest) -> None:
        """Adds an event where the Server must have handled it.

        Workers ask at the same time, and their answers can arrive in another order than the
        Server gave them. An accepted request comes before what it has led to: the refusal of
        another worker because this completion closed the run, or the poll of the next attempt.
        That holds only if it began before the other one's answer was there. Otherwise the
        order stays, and trace_check reports it.
        """
        op, _, attempt_num, outcome, _, _ = event
        at = len(self.events)
        if outcome == "accepted" and op != "close":
            for index, (other, _, other_attempt, other_outcome, other_reason, _) in enumerate(self.events):
                closed = (
                    self.kind == "workflow"
                    and op == "complete"
                    and other_outcome == "refused"
                    and other_reason in CLOSED_RUN_REASONS
                )
                if (closed or (other == "poll" and other_attempt > attempt_num)) and request.began < self.ended[index]:
                    at = index
                    break
        self.events.insert(at, event)
        self.ended.insert(at, request.ended)


class _LeaseTaskRenderer:
    """Projects one recorded task's lease observations into Lean Lease.step trace lines."""

    def __init__(self, task_key: str, trace: _LeaseTaskTrace) -> None:
        self.trace = trace
        abandon_flag = "1" if trace.abandon else "0"
        self.lines: list[str] = [f"# lease task {task_key}", f"lease_run\t{trace.kind}\t{abandon_flag}"]
        self.worker_ids: dict[str, int] = {}
        self.worker_token: dict[int, int] = {}
        self.active_tok_by_attempt: dict[int, int] = {}
        self.next_token = 1
        self.current_attempt = 0
        self.holder = 0
        self.task_status = "ready"
        self.run_closed = False

    def _ensure_worker(self, wid_str: str) -> tuple[int, int]:
        if wid_str not in self.worker_ids:
            widx = len(self.worker_ids)
            self.worker_ids[wid_str] = widx
            self.lines.append(f"lease_op\tregister\t{widx}\tregistered")
            self.worker_token[widx] = self.next_token
            self.next_token += 1
        widx = self.worker_ids[wid_str]
        return widx, self.worker_token[widx]

    def _rotate_worker(self, widx: int) -> None:
        self.lines.append(f"lease_op\tregister\t{widx}\tregistered")
        self.worker_token[widx] = self.next_token
        self.next_token += 1
        if self.task_status == "leased" and self.trace.kind == "workflow" and self.holder == widx:
            self.task_status = "ready"

    def _expire_current(self) -> None:
        self.lines.append("lease_op\tadvance\t61")
        self.lines.append("lease_op\texpire\taccepted")
        self.task_status = "ready"

    def _sync_attempt_before_poll(self, target_attempt: int, widx: int) -> None:
        while self.current_attempt + 1 < target_attempt:
            if self.task_status == "leased":
                self._expire_current()
            self.lines.append(f"lease_op\tpoll\t{widx}\t0\tdelivered")
            self.current_attempt += 1
            self._expire_current()
        if self.task_status == "leased" and target_attempt == self.current_attempt + 1:
            self._expire_current()

    def _emit_close(self, mode: str) -> None:
        if self.run_closed:
            return
        self.lines.append(f"lease_op\tclose\t{mode}\taccepted")
        self.run_closed = True
        if not (self.trace.kind == "activity" and self.trace.abandon and mode == "cooperatively_cancelled"):
            self.task_status = "closed"

    def _emit_action(
        self,
        op: str,
        wid_str: str,
        attempt_num: int,
        outcome: str,
        reason: str,
        token_rotated: bool,
    ) -> None:
        if outcome == "refused" and reason in CLAIM_CUT_FENCE_REASONS:
            # Server #1811 / #1875 claim-cut fences return the task to ready
            # (modeled in History/Model.lean rather than Lease/Model.lean).
            self.lines.append(f"# claim-cut fence ({reason}) requeued attempt {attempt_num}")
            return
        widx, tok = self._ensure_worker(wid_str)
        claim_tok = self.active_tok_by_attempt.get(attempt_num, tok)
        rotated_refusal = (
            reason in ("stale_worker_registration", "lease_credential_mismatch")
            or (token_rotated and reason in ROTATED_REFUSAL_REASONS)
        )
        if outcome == "refused" and rotated_refusal and claim_tok == self.worker_token[widx]:
            if self.trace.kind == "activity" and self.task_status == "leased":
                # An activity attempt outlives its registration (Server #2033),
                # so a refusal means its lease ended first.
                self._expire_current()
            self._rotate_worker(widx)
        elif outcome == "refused" and reason == "lease_expired":
            self.lines.append("lease_op\tadvance\t61")
        elif outcome == "refused" and reason in CLOSED_RUN_REASONS and not self.run_closed:
            self._emit_close("cancelled")
        if outcome == "refused":
            self.lines.append(f"# refused: {reason or 'without a reason'}")
        self.lines.append(f"lease_op\t{op}\t{widx}\t{claim_tok}\t{attempt_num}\t{outcome}")
        if outcome == "accepted":
            if op == "fail_retry":
                self.task_status = "ready"
            elif op == "complete":
                self.task_status = "closed"

    def render(self) -> list[str]:
        if not self.trace.events:
            return []
        attempts_seen = [ev[2] for ev in self.trace.events if ev[0] == "poll"]
        if attempts_seen == sorted(attempts_seen):
            stream = self.trace.events
        else:
            ordered = sorted(
                enumerate(self.trace.events),
                key=lambda pair: (pair[1][2] if pair[1][0] != "close" else 10**9, pair[0]),
            )
            stream = [ev for _, ev in ordered]

        recorded = "stale_attempt" if self.trace.kind == "activity" else "already_completed"
        repeated = {(op, attempt) for op, _, attempt, outcome, reason, _ in stream if outcome == "refused" and reason == recorded}
        repeated -= {(op, attempt) for op, _, attempt, outcome, _, _ in stream if outcome == "accepted"}
        for op, wid_str, attempt_num, outcome, reason, token_rotated in stream:
            if op == "close":
                self._emit_close(reason)
            elif op == "unanswered":
                # A kill took the answer. If a repeat is refused as one, the Server had
                # recorded the request. Wrong guesses show: another attempt would follow.
                if (reason, attempt_num) in repeated and self.task_status == "leased" and attempt_num == self.current_attempt:
                    self.lines.append("# the answer to this one was lost")
                    self._emit_action(reason, wid_str, attempt_num, "accepted", "", False)
            elif op == "poll":
                widx, tok = self._ensure_worker(wid_str)
                self._sync_attempt_before_poll(attempt_num, widx)
                self.lines.append(f"lease_op\tpoll\t{widx}\t0\t{outcome}")
                self.current_attempt += 1
                self.active_tok_by_attempt[attempt_num] = tok
                self.holder = widx
                self.task_status = "leased"
            else:
                self._emit_action(op, wid_str, attempt_num, outcome, reason, token_rotated)
        return self.lines


class SoakTraceRecorder:
    """Thread-safe recorder emitting Lean trace_check logs for History, Receipts, and Lease."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._history_lines: list[str] = []
        self._receipt_ops: dict[str, list[tuple[str, ...]]] = {}
        self._receipt_first_id: dict[tuple[str, str, str], str] = {}
        self._receipt_closed: set[str] = set()
        self._lease_tasks: dict[str, _LeaseTaskTrace] = {}

    def record_run_history(
        self,
        workflow_id: str,
        run_id: str,
        events: list[dict[str, Any]],
        *,
        allow_abandoned_post_cancel: bool = False,
    ) -> None:
        flag = "1" if allow_abandoned_post_cancel else "0"
        lines = [f"run\t{workflow_id}/{run_id}\t{flag}"]
        for ev in events:
            seq = ev.get("sequence")
            et = str(ev.get("event_type") or "")
            payload = ev.get("payload") if isinstance(ev.get("payload"), dict) else {}
            attempt_id = str(payload.get("activity_attempt_id") or "")
            if attempt_id:
                lines.append(f"event\t{seq}\t{et}\t{attempt_id}")
            else:
                lines.append(f"event\t{seq}\t{et}")
        with self._lock:
            self._history_lines.extend(lines)

    def record_receipt(
        self,
        workflow_id: str,
        kind: str,
        key: str,
        name: str,
        arg_int: int,
        status: int,
        body: Any,
    ) -> None:
        if status in TRANSIENT_HTTP_STATUSES:
            return
        with self._lock:
            first_key = (workflow_id, kind, key)
            outcome, new_first, closed_before = _classify_receipt_outcome(
                kind, status, body, self._receipt_first_id.get(first_key)
            )
            if new_first is not None:
                self._receipt_first_id[first_key] = new_first
            ops = self._receipt_ops.setdefault(workflow_id, [])
            if closed_before and workflow_id not in self._receipt_closed:
                ops.append(("close",))
                self._receipt_closed.add(workflow_id)
            ops.append(("op", kind, key, name, "-", outcome, str(arg_int)))

    def record_receipt_close(self, workflow_id: str) -> None:
        with self._lock:
            if workflow_id in self._receipt_ops and workflow_id not in self._receipt_closed:
                self._receipt_ops[workflow_id].append(("close",))
                self._receipt_closed.add(workflow_id)

    def record_lease_poll(
        self,
        kind: str,
        task_key: str,
        worker_id: str,
        attempt_num: int,
        *,
        abandon: bool = False,
    ) -> None:
        with self._lock:
            trace = self._lease_tasks.get(task_key)
            if trace is None:
                trace = _LeaseTaskTrace(kind=kind, abandon=abandon)
                self._lease_tasks[task_key] = trace
            trace.add(("poll", worker_id, attempt_num, "delivered", "", False), LAST_REQUEST)

    def record_lease_action(
        self,
        kind: str,
        task_key: str,
        action: str,
        worker_id: str,
        attempt_num: int,
        status: int,
        body: Any,
        *,
        token_rotated: bool = False,
    ) -> None:
        if status in TRANSIENT_HTTP_STATUSES:
            return
        outcome, reason = _classify_lease_outcome(action, status, body)
        with self._lock:
            trace = self._lease_tasks.get(task_key)
            if trace is None:
                trace = _LeaseTaskTrace(kind=kind, abandon=False)
                self._lease_tasks[task_key] = trace
            trace.add((action, worker_id, attempt_num, outcome, reason, token_rotated), LAST_REQUEST)

    def record_unanswered(self, task_key: str, action: str, worker_id: str, attempt_num: int) -> None:
        with self._lock:
            trace = self._lease_tasks.get(task_key)
            if trace is not None:
                trace.add(("unanswered", worker_id, attempt_num, "", action, False), LAST_REQUEST)

    def record_lease_close(self, task_key: str, mode: str = "cooperatively_cancelled") -> None:
        with self._lock:
            trace = self._lease_tasks.get(task_key)
            if trace is not None:
                trace.add(("close", "", 0, "accepted", mode, False), LAST_REQUEST)

    @staticmethod
    def _render_receipt_lines(receipt_ops: dict[str, list[tuple[str, ...]]]) -> list[str]:
        lines: list[str] = []
        for wf_id, ops in receipt_ops.items():
            lines.append(f"receipt_run\t{wf_id}")
            for entry in ops:
                if entry[0] == "close":
                    lines.append("receipt_close")
                else:
                    _, kind, key, name, target, outcome, arg_str = entry
                    lines.append(f"receipt_op\t{kind}\t{key}\t{name}\t{target}\t{outcome}\t{arg_str}")
        return lines

    def render_lines(self) -> list[str]:
        with self._lock:
            lines = list(self._history_lines)
            lines.extend(self._render_receipt_lines(self._receipt_ops))
            for task_key, trace in self._lease_tasks.items():
                lines.extend(_LeaseTaskRenderer(task_key, trace).render())
            return lines


class SoakRunner:
    def __init__(
        self,
        client: ServerClient,
        queue: str,
        shapes: tuple[str, ...],
        duration_seconds: float,
        drain_seconds: float,
        concurrency: int,
        worker_churn_seconds: float,
        duplicate_rate: float,
        restart_container: str | None,
        restart_interval: float,
        seed: int,
        restart_containers: tuple[str, ...] = (),
        max_server_memory_mb: float | None = None,
        absent_tasks: int = 0,
    ) -> None:
        self.client = client
        self.absent_tasks = absent_tasks
        self.queue = queue
        self.shapes = shapes
        self.duration_seconds = duration_seconds
        self.drain_seconds = drain_seconds
        self.concurrency = concurrency
        self.worker_churn_seconds = worker_churn_seconds
        self.duplicate_rate = duplicate_rate
        containers = list(restart_containers)
        if restart_container and restart_container not in containers:
            containers.insert(0, restart_container)
        self.restart_containers = tuple(containers)
        self.restart_container = self.restart_containers[0] if self.restart_containers else None
        self.restart_interval = restart_interval
        self.max_server_memory_mb = max_server_memory_mb
        self.record_trace = False
        self.trace_recorder = SoakTraceRecorder()
        self.seed = seed
        self._restart_idx = 0

        self.stop_launching = threading.Event()
        self.stop_workers = threading.Event()
        self.records_lock = threading.Lock()
        self.records: list[RunRecord] = []
        self.worker_tokens_lock = threading.Lock()
        self.worker_tokens: dict[str, str] = {}
        self.registrations_sent: dict[str, int] = {}
        self.registrations_answered: dict[str, int] = {}
        self.worker_last_hb: dict[str, float] = {}
        self.poll_counter_lock = threading.Lock()
        self.poll_counter = 0

    @property
    def _trace_lines(self) -> list[str]:
        return self.trace_recorder.render_lines()

    def _next_poll_id(self, prefix: str) -> str:
        with self.poll_counter_lock:
            self.poll_counter += 1
            return f"{prefix}-{self.poll_counter}"

    def _register_worker(self, worker_id: str) -> str | None:
        with self.worker_tokens_lock:
            self.registrations_sent[worker_id] = self.registrations_sent.get(worker_id, 0) + 1
        try:
            return self._send_registration(worker_id)
        finally:
            with self.worker_tokens_lock:
                self.registrations_answered[worker_id] = self.registrations_answered.get(worker_id, 0) + 1

    def _send_registration(self, worker_id: str) -> str | None:
        status, body = self.client.call(
            "POST",
            "/api/worker/register",
            {
                "worker_id": worker_id,
                "task_queue": self.queue,
                "runtime": "python",
                "sdk_version": "soak-chaos",
                "supported_workflow_types": ["soak-absent"] if worker_id == ABSENT_WORKER else [
                    "soak-fanout",
                    "soak-timer-signal",
                    "soak-continue-chain",
                    "soak-child-tree",
                    "soak-child-leaf",
                    "soak-cancel-abandon",
                    "soak-update-race",
                ],
                "supported_activity_types": [
                    "soak-act-work",
                    "soak-act-abandon",
                    "soak-act-ordinary",
                ],
                "capabilities": [
                    "lease_registration_token",
                    "cooperative_cancellation",
                    "workflow_updates",
                ],
                "workflow_command_contracts": {
                    "soak-update-race": {
                        "signals": ["done"],
                        "signal_contracts": [],
                        "updates": ["bump"],
                        "update_validators": [],
                        "update_contracts": [
                            {
                                "name": "bump",
                                "parameters": [
                                    {
                                        "name": "value",
                                        "type": "int",
                                        "required": True,
                                        "variadic": False,
                                        "default_available": False,
                                        "allows_null": False,
                                    }
                                ],
                            }
                        ],
                    }
                },
                "capability_manifest": {
                    "local_activities": {"supported": False, "minimum_protocol_version": "1.18"},
                    "worker_sessions": {"supported": False, "minimum_protocol_version": "1.18"},
                    "sticky_execution": {"supported": False, "minimum_protocol_version": "1.18"},
                },
            },
            worker=True,
        )
        if status in (200, 201) and isinstance(body, dict) and body.get("registration_token"):
            tok = str(body["registration_token"])
            with self.worker_tokens_lock:
                self.worker_tokens[worker_id] = tok
                self.worker_last_hb[worker_id] = time.monotonic()
            return tok
        if status not in (0, 500, 502, 503, 504):
            with self.client.metrics.lock:
                if len(self.client.metrics.registration_errors) < 20:
                    self.client.metrics.registration_errors.append(
                        f"register {worker_id}: HTTP {status}: {str(body)[:240]}"
                    )
        return None

    def _worker_epoch(self, worker_id: str) -> int:
        with self.worker_tokens_lock:
            return self.registrations_answered.get(worker_id, 0)

    def _token_rotated(self, worker_id: str, token: str, start_epoch: int) -> bool:
        """Whether the worker registered again since `start_epoch`. A registration on
        its way at that time counts: the Server may have applied it before it answers."""
        with self.worker_tokens_lock:
            return (
                self.worker_tokens.get(worker_id) != token
                or self.registrations_sent.get(worker_id, 0) != start_epoch
            )

    def _get_token(self, worker_id: str) -> str:
        with self.worker_tokens_lock:
            tok = self.worker_tokens.get(worker_id)
        if tok:
            return tok
        return self._register_worker(worker_id) or ""

    def _fetch_history(self, workflow_id: str, run_id: str) -> list[dict[str, Any]]:
        path = f"/api/workflows/{workflow_id}/runs/{run_id}/history"
        events: list[dict[str, Any]] = []
        query = ""
        while True:
            status, body = self._call_retry_transient("GET", path + query, attempts=10)
            if status != 200 or not isinstance(body, dict):
                return []
            events.extend(body.get("events") or [])
            token = body.get("next_page_token")
            if not token:
                return events
            query = "?" + urllib.parse.urlencode({"next_page_token": token})

    def _workflow_step(self, worker_id: str, rng: _DeterministicRng) -> bool:
        token = self._get_token(worker_id)
        if not token:
            return False
        reg_epoch = self._worker_epoch(worker_id)
        status, body = self.client.call(
            "POST",
            "/api/worker/workflow-tasks/poll",
            {
                "worker_id": worker_id,
                "task_queue": self.queue,
                "timeout_seconds": 1,
                "poll_request_id": self._next_poll_id(f"wf-{worker_id}"),
                "registration_token": token,
            },
            worker=True,
            timeout=5.0,
        )
        if status == 409:
            self._register_worker(worker_id)
            return False
        if status != 200 or not isinstance(body, dict) or not isinstance(body.get("task"), dict):
            return False

        task = body["task"]
        task_id = task["task_id"]
        wf_id = task["workflow_id"]
        run_id = task["run_id"]
        wf_type = task["workflow_type"]
        attempt = task["workflow_task_attempt"]
        wf_task_key = f"wf:{task_id}"
        if self.record_trace:
            self.trace_recorder.record_lease_poll("workflow", wf_task_key, worker_id, int(attempt))
        events = task.get("history_events") or self._fetch_history(wf_id, run_id)

        commands = self._decide_workflow_commands(wf_type, task, events, worker_id, token)
        if commands is None:
            return True

        complete_payload = {
            "lease_owner": worker_id,
            "registration_token": token,
            "workflow_task_attempt": attempt,
            "commands": commands,
        }
        st_c, body_c = self._call_retry_transient(
            "POST",
            f"/api/worker/workflow-tasks/{task_id}/complete",
            complete_payload,
            worker=True,
            unanswered=partial(self.trace_recorder.record_unanswered, wf_task_key, "complete", worker_id, int(attempt)),
        )
        if self.record_trace:
            self.trace_recorder.record_lease_action(
                "workflow",
                wf_task_key,
                "complete",
                worker_id,
                int(attempt),
                st_c,
                body_c,
                token_rotated=self._token_rotated(worker_id, token, reg_epoch),
            )
        if st_c == 409 and self._get_token(worker_id) != token:
            self._register_worker(worker_id)
            return True
        # Adversarial duplicate completion retry.
        if rng.unit_float() < self.duplicate_rate:
            with self.client.metrics.lock:
                self.client.metrics.duplicate_probes += 1
            st_dup, body_dup = self.client.call(
                "POST",
                f"/api/worker/workflow-tasks/{task_id}/complete",
                complete_payload,
                worker=True,
            )
            if self.record_trace:
                self.trace_recorder.record_lease_action(
                    "workflow",
                    wf_task_key,
                    "complete",
                    worker_id,
                    int(attempt),
                    st_dup,
                    body_dup,
                    token_rotated=self._token_rotated(worker_id, token, reg_epoch),
                )
        return True

    @staticmethod
    def _wait_command() -> list[dict[str, Any]]:
        """Advances an intermediate workflow turn cleanly while waiting on in-flight work."""
        return [{"type": "record_side_effect", "result": avro_envelope("wait")}]

    @staticmethod
    def _decide_fanout(by_type: dict[str, list[dict[str, Any]]]) -> list[dict[str, Any]]:
        if not by_type.get("ActivityScheduled"):
            return [
                {
                    "type": "schedule_activity",
                    "activity_type": "soak-act-work",
                    "arguments": avro_envelope([i]),
                    "retry_policy": {"max_attempts": 10, "backoff_seconds": [0]},
                }
                for i in range(4)
            ]
        completed = len(by_type.get("ActivityCompleted", []))
        if completed >= 4:
            return [{"type": "complete_workflow", "result": avro_envelope(completed)}]
        return SoakRunner._wait_command()

    @staticmethod
    def _decide_timer_signal(by_type: dict[str, list[dict[str, Any]]]) -> list[dict[str, Any]]:
        if not by_type.get("TimerScheduled"):
            return [
                {"type": "start_timer", "delay_seconds": 1},
                {"type": "open_signal_wait", "signal_name": "go"},
            ]
        timers_fired = len(by_type.get("TimerFired", []))
        signals = len(by_type.get("SignalReceived", [])) + len(by_type.get("SignalApplied", []))
        if timers_fired >= 1 and signals >= 1:
            return [{"type": "complete_workflow", "result": avro_envelope("timer-and-signal-ok")}]
        if signals == 0:
            return [{"type": "open_signal_wait", "signal_name": "go"}]
        return SoakRunner._wait_command()

    @staticmethod
    def _decode_chain_step(task: dict[str, Any]) -> int:
        args_env = task.get("arguments")
        blob = args_env.get("blob") if isinstance(args_env, dict) else None
        if not blob:
            return 0
        try:
            decoded = avro_decode(blob)
            if isinstance(decoded, list) and decoded and isinstance(decoded[0], int):
                return decoded[0]
        except Exception:  # noqa: BLE001
            return 0
        return 0

    def _decide_continue_chain(
        self, task: dict[str, Any], by_type: dict[str, list[dict[str, Any]]]
    ) -> list[dict[str, Any]]:
        step = self._decode_chain_step(task)
        if not by_type.get("ActivityScheduled"):
            return [
                {
                    "type": "schedule_activity",
                    "activity_type": "soak-act-work",
                    "arguments": avro_envelope([step]),
                    "retry_policy": {"max_attempts": 10, "backoff_seconds": [0]},
                }
            ]
        if len(by_type.get("ActivityCompleted", [])) >= 1:
            if step < 2:
                return [{"type": "continue_as_new", "arguments": avro_envelope([step + 1])}]
            return [{"type": "complete_workflow", "result": avro_envelope(step)}]
        return SoakRunner._wait_command()

    @staticmethod
    def _decide_child_tree(by_type: dict[str, list[dict[str, Any]]]) -> list[dict[str, Any]]:
        children_started = len(by_type.get("ChildWorkflowScheduled", [])) + len(
            by_type.get("ChildRunStarted", [])
        )
        if children_started == 0:
            return [
                {
                    "type": "start_child_workflow",
                    "workflow_type": "soak-child-leaf",
                    "arguments": avro_envelope([i]),
                }
                for i in range(2)
            ]
        children_done = len(by_type.get("ChildRunCompleted", []))
        if children_done >= 2:
            return [{"type": "complete_workflow", "result": avro_envelope(children_done)}]
        return SoakRunner._wait_command()

    @staticmethod
    def _decide_child_leaf(by_type: dict[str, list[dict[str, Any]]]) -> list[dict[str, Any]]:
        if not by_type.get("ActivityScheduled"):
            return [
                {
                    "type": "schedule_activity",
                    "activity_type": "soak-act-work",
                    "arguments": avro_envelope([1]),
                    "retry_policy": {"max_attempts": 10, "backoff_seconds": [0]},
                }
            ]
        if len(by_type.get("ActivityCompleted", [])) >= 1:
            return [{"type": "complete_workflow", "result": avro_envelope("leaf-done")}]
        return SoakRunner._wait_command()

    def _decide_cancel_abandon(
        self,
        task: dict[str, Any],
        by_type: dict[str, list[dict[str, Any]]],
        worker_id: str,
        token: str,
    ) -> list[dict[str, Any]]:
        if not by_type.get("ActivityScheduled"):
            return [
                {
                    "type": "schedule_activity",
                    "activity_type": "soak-act-abandon",
                    "arguments": avro_envelope([1]),
                    "start_to_close_timeout": 120,
                    "schedule_to_close_timeout": 240,
                    "cancellation_policy": "abandon",
                    "retry_policy": {"max_attempts": 10, "backoff_seconds": [0]},
                },
                {
                    "type": "schedule_activity",
                    "activity_type": "soak-act-ordinary",
                    "arguments": avro_envelope([2]),
                    "start_to_close_timeout": 120,
                    "retry_policy": {"max_attempts": 10, "backoff_seconds": [0]},
                },
            ]
        coop_reqs = by_type.get("CooperativeCancellationRequested", [])
        if not coop_reqs:
            return SoakRunner._wait_command()
        if not by_type.get("CooperativeCancellationDelivered"):
            req_id = (coop_reqs[0].get("payload") or {}).get("request_id") or coop_reqs[0].get(
                "workflow_command_id"
            )
            if req_id:
                self._call_retry_transient(
                    "POST",
                    f"/api/worker/workflow-tasks/{task['task_id']}/deliver-cancellation",
                    {
                        "lease_owner": worker_id,
                        "registration_token": token,
                        "workflow_task_attempt": task["workflow_task_attempt"],
                        "request_id": req_id,
                        "sequence": 1,
                        "call_kind": "activity",
                    },
                    worker=True,
                )
        return [{"type": "complete_workflow", "result": avro_envelope(None)}]

    @staticmethod
    def _decide_update_race(by_type: dict[str, list[dict[str, Any]]]) -> list[dict[str, Any]]:
        # One task can bring several updates, and every one needs its answer
        # before the workflow completes.
        applied = [event["payload"]["update_id"] for event in by_type.get("UpdateApplied", [])]
        answered = {event["payload"]["update_id"] for event in by_type.get("UpdateCompleted", [])}
        commands: list[dict[str, Any]] = [
            {"type": "complete_update", "update_id": update_id, "result": avro_envelope(number)}
            for number, update_id in enumerate(applied, 1)
            if update_id not in answered
        ]
        if len(applied) >= 2:
            commands.append({"type": "complete_workflow", "result": avro_envelope(len(applied))})
        if commands:
            return commands
        if not by_type.get("SignalWaitOpened"):
            return [{"type": "open_signal_wait", "signal_name": "done"}]
        return SoakRunner._wait_command()

    def _decide_workflow_commands(
        self,
        wf_type: str,
        task: dict[str, Any],
        events: list[dict[str, Any]],
        worker_id: str,
        token: str,
    ) -> list[dict[str, Any]] | None:
        by_type: dict[str, list[dict[str, Any]]] = {}
        for ev in events:
            by_type.setdefault(str(ev.get("event_type")), []).append(ev)

        if wf_type == "soak-fanout":
            return self._decide_fanout(by_type)
        if wf_type == "soak-timer-signal":
            return self._decide_timer_signal(by_type)
        if wf_type == "soak-continue-chain":
            return self._decide_continue_chain(task, by_type)
        if wf_type == "soak-child-tree":
            return self._decide_child_tree(by_type)
        if wf_type == "soak-child-leaf":
            return self._decide_child_leaf(by_type)
        if wf_type == "soak-cancel-abandon":
            return self._decide_cancel_abandon(task, by_type, worker_id, token)
        if wf_type == "soak-update-race":
            return self._decide_update_race(by_type)
        return [{"type": "complete_workflow", "result": avro_envelope(None)}]

    def _wait_for_cancellation(
        self,
        wf_id: str,
        worker_id: str,
        token: str,
        task_id: str,
        attempt_id: str,
        act_task_key: str = "",
        attempt_num: int = 1,
        reg_epoch: int = 0,
    ) -> bool:
        """Waits until cooperative cancel closes the run; returns False if token rotated."""
        wait_until = time.monotonic() + WORKFLOW_TASK_SECONDS
        last_hb = time.monotonic()
        while time.monotonic() < wait_until and not self.stop_workers.is_set():
            st_w, desc_w = self.client.call("GET", f"/api/workflows/{wf_id}")
            if st_w == 200 and isinstance(desc_w, dict) and desc_w.get("status") == "cancelled":
                if self.record_trace and act_task_key:
                    self.trace_recorder.record_lease_close(act_task_key, "cooperatively_cancelled")
                return True
            if time.monotonic() - last_hb >= 2.0:
                if self._get_token(worker_id) != token:
                    return False
                st_hb, body_hb = self.client.call(
                    "POST",
                    f"/api/worker/activity-tasks/{task_id}/heartbeat",
                    {
                        "lease_owner": worker_id,
                        "registration_token": token,
                        "activity_attempt_id": attempt_id,
                    },
                    worker=True,
                )
                if self.record_trace and act_task_key:
                    self.trace_recorder.record_lease_action(
                        "activity",
                        act_task_key,
                        "heartbeat",
                        worker_id,
                        attempt_num,
                        st_hb,
                        body_hb,
                        token_rotated=self._token_rotated(worker_id, token, reg_epoch),
                    )
                last_hb = time.monotonic()
            time.sleep(0.5)
        return True

    def _activity_step(self, worker_id: str, rng: _DeterministicRng) -> bool:
        token = self._get_token(worker_id)
        if not token:
            return False
        reg_epoch = self._worker_epoch(worker_id)
        status, body = self.client.call(
            "POST",
            "/api/worker/activity-tasks/poll",
            {
                "worker_id": worker_id,
                "task_queue": self.queue,
                "timeout_seconds": 1,
                "poll_request_id": self._next_poll_id(f"act-{worker_id}"),
                "registration_token": token,
            },
            worker=True,
            timeout=5.0,
        )
        if status == 409:
            self._register_worker(worker_id)
            return False
        if status != 200 or not isinstance(body, dict) or not isinstance(body.get("task"), dict):
            return False

        task = body["task"]
        task_id = task["task_id"]
        attempt_id = task["activity_attempt_id"]
        attempt_num = int(task.get("attempt_number") or 1)
        act_type = task["activity_type"]
        act_task_key = f"act:{task.get('activity_execution_id') or task_id}"
        if self.record_trace:
            self.trace_recorder.record_lease_poll(
                "activity",
                act_task_key,
                worker_id,
                attempt_num,
                abandon=(act_type == "soak-act-abandon"),
            )

        st_hb, body_hb = self.client.call(
            "POST",
            f"/api/worker/activity-tasks/{task_id}/heartbeat",
            {
                "lease_owner": worker_id,
                "registration_token": token,
                "activity_attempt_id": attempt_id,
            },
            worker=True,
        )
        if self.record_trace:
            self.trace_recorder.record_lease_action(
                "activity",
                act_task_key,
                "heartbeat",
                worker_id,
                attempt_num,
                st_hb,
                body_hb,
                token_rotated=self._token_rotated(worker_id, token, reg_epoch),
            )

        wf_id = task.get("workflow_id")
        if act_type in ("soak-act-abandon", "soak-act-ordinary") and wf_id:
            if not self._wait_for_cancellation(
                str(wf_id), worker_id, token, task_id, attempt_id, act_task_key, attempt_num, reg_epoch
            ):
                return True

        if act_type == "soak-act-work" and attempt_num == 1 and rng.unit_float() < 0.2:
            st_f, body_f = self._call_retry_transient(
                "POST",
                f"/api/worker/activity-tasks/{task_id}/fail",
                {
                    "lease_owner": worker_id,
                    "registration_token": token,
                    "activity_attempt_id": attempt_id,
                    "failure": {
                        "type": "TransientSoakError",
                        "message": "injected retryable failure",
                        "non_retryable": False,
                    },
                },
                worker=True,
                unanswered=partial(self.trace_recorder.record_unanswered, act_task_key, "fail_retry", worker_id, attempt_num),
            )
            if self.record_trace:
                self.trace_recorder.record_lease_action(
                    "activity",
                    act_task_key,
                    "fail_retry",
                    worker_id,
                    attempt_num,
                    st_f,
                    body_f,
                    token_rotated=self._token_rotated(worker_id, token, reg_epoch),
                )
            if st_f == 409 and self._get_token(worker_id) != token:
                self._register_worker(worker_id)
            return True

        complete_body = {
            "lease_owner": worker_id,
            "registration_token": token,
            "activity_attempt_id": attempt_id,
            "result": avro_envelope("ok"),
        }
        st_c, body_c = self._call_retry_transient(
            "POST",
            f"/api/worker/activity-tasks/{task_id}/complete",
            complete_body,
            worker=True,
            unanswered=partial(self.trace_recorder.record_unanswered, act_task_key, "complete", worker_id, attempt_num),
        )
        if self.record_trace:
            self.trace_recorder.record_lease_action(
                "activity",
                act_task_key,
                "complete",
                worker_id,
                attempt_num,
                st_c,
                body_c,
                token_rotated=self._token_rotated(worker_id, token, reg_epoch),
            )
        if st_c == 409 and self._get_token(worker_id) != token:
            self._register_worker(worker_id)
            return True
        if rng.unit_float() < self.duplicate_rate:
            with self.client.metrics.lock:
                self.client.metrics.duplicate_probes += 1
            st_dup, body_dup = self.client.call(
                "POST",
                f"/api/worker/activity-tasks/{task_id}/complete",
                complete_body,
                worker=True,
            )
            if self.record_trace:
                self.trace_recorder.record_lease_action(
                    "activity",
                    act_task_key,
                    "complete",
                    worker_id,
                    attempt_num,
                    st_dup,
                    body_dup,
                    token_rotated=self._token_rotated(worker_id, token, reg_epoch),
                )
        return True

    def _call_retry_transient(
        self,
        method: str,
        path: str,
        payload: dict[str, Any] | None = None,
        *,
        worker: bool = False,
        attempts: int = 20,
        unanswered: Callable[[], None] | None = None,
    ) -> tuple[int, Any]:
        status, body = 0, {}
        for _ in range(attempts):
            status, body = self.client.call(method, path, payload, worker=worker, unanswered=unanswered)
            if status not in (0, 500, 502, 503, 504):
                return status, body
            time.sleep(0.25)
        return status, body

    def _send_keyed_signal_with_probes(self, workflow_id: str, key: str) -> None:
        good_body = {"request_id": key, "input": avro_envelope(["go"])}
        st1, ans1 = self._call_retry_transient(
            "POST", f"/api/workflows/{workflow_id}/signal/go", good_body
        )
        if self.record_trace:
            self.trace_recorder.record_receipt(workflow_id, "signal", key, "go", 1, st1, ans1)
        if st1 not in (200, 201, 202) or not isinstance(ans1, dict):
            return
        cmd1 = ans1.get("command_id")
        # Duplicate retry with identical intent -> must return same command_id.
        with self.client.metrics.lock:
            self.client.metrics.duplicate_probes += 1
        st2, ans2 = self._call_retry_transient(
            "POST", f"/api/workflows/{workflow_id}/signal/go", good_body
        )
        if self.record_trace:
            self.trace_recorder.record_receipt(workflow_id, "signal", key, "go", 1, st2, ans2)
        if st2 in (200, 201, 202) and isinstance(ans2, dict) and cmd1 and ans2.get("command_id") != cmd1:
            with self.client.metrics.lock:
                self.client.metrics.receipt_violations.append(
                    f"{workflow_id} key={key}: duplicate returned {ans2.get('command_id')} != {cmd1}"
                )
        # Conflicting intent under same key -> must return 409 naming cmd1.
        with self.client.metrics.lock:
            self.client.metrics.conflict_probes += 1
        bad_body = {"request_id": key, "input": avro_envelope(["different"])}
        st3, ans3 = self._call_retry_transient(
            "POST", f"/api/workflows/{workflow_id}/signal/go", bad_body
        )
        if self.record_trace:
            self.trace_recorder.record_receipt(workflow_id, "signal", key, "go", 2, st3, ans3)
        if st3 == 409 and isinstance(ans3, dict):
            retained = ans3.get("retained_command_id") or ans3.get("command_id")
            if cmd1 and retained != cmd1:
                with self.client.metrics.lock:
                    self.client.metrics.receipt_violations.append(
                        f"{workflow_id} key={key}: conflict named {retained} != {cmd1}"
                    )
        elif st3 in (200, 201, 202):
            with self.client.metrics.lock:
                self.client.metrics.receipt_violations.append(
                    f"{workflow_id} key={key}: conflicting intent was accepted ({st3}): {ans3}"
                )

    def _send_keyed_updates_with_probes(self, workflow_id: str) -> None:
        for step in (1, 2):
            key = f"upd-{workflow_id}-{step}"
            good_body = {
                "request_id": key,
                "input": avro_envelope([step]),
                "wait_for": "accepted",
            }
            st1, ans1 = self._call_retry_transient(
                "POST", f"/api/workflows/{workflow_id}/update/bump", good_body
            )
            if self.record_trace:
                self.trace_recorder.record_receipt(workflow_id, "update", key, "bump", step, st1, ans1)
            if st1 not in (200, 201, 202) or not isinstance(ans1, dict):
                continue
            uid1 = ans1.get("update_id")
            with self.client.metrics.lock:
                self.client.metrics.duplicate_probes += 1
            st2, ans2 = self._call_retry_transient(
                "POST", f"/api/workflows/{workflow_id}/update/bump", good_body
            )
            if self.record_trace:
                self.trace_recorder.record_receipt(workflow_id, "update", key, "bump", step, st2, ans2)
            if st2 in (200, 201, 202) and isinstance(ans2, dict) and uid1 and ans2.get("update_id") != uid1:
                with self.client.metrics.lock:
                    self.client.metrics.receipt_violations.append(
                        f"{workflow_id} update key={key}: duplicate returned {ans2.get('update_id')} != {uid1}"
                    )
            with self.client.metrics.lock:
                self.client.metrics.conflict_probes += 1
            bad_body = {
                "request_id": key,
                "input": avro_envelope([step + 100]),
                "wait_for": "accepted",
            }
            st3, ans3 = self._call_retry_transient(
                "POST", f"/api/workflows/{workflow_id}/update/bump", bad_body
            )
            if self.record_trace:
                self.trace_recorder.record_receipt(workflow_id, "update", key, "bump", step + 100, st3, ans3)
            if st3 in (200, 201, 202):
                with self.client.metrics.lock:
                    self.client.metrics.receipt_violations.append(
                        f"{workflow_id} update key={key}: conflicting intent was accepted ({st3}): {ans3}"
                    )

    def _launch_one(self, idx: int, shape: str) -> None:
        wf_id = f"soak-{self.seed}-{shape}-{idx}"
        wf_type = f"soak-{shape}"
        inp = [0] if shape == "continue-chain" else [idx]
        status, body = self.client.call(
            "POST",
            "/api/workflows",
            {
                "workflow_id": wf_id,
                "workflow_type": wf_type,
                "task_queue": self.queue,
                "input": avro_envelope(inp),
            },
        )
        if status not in (200, 201) or not isinstance(body, dict) or not body.get("run_id"):
            return
        rec = RunRecord(
            workflow_id=wf_id,
            shape=shape,
            initial_run_id=str(body["run_id"]),
            expected_status="cancelled" if shape == "cancel-abandon" else "completed",
        )
        with self.records_lock:
            self.records.append(rec)
        with self.client.metrics.lock:
            self.client.metrics.started_by_shape[shape] = (
                self.client.metrics.started_by_shape.get(shape, 0) + 1
            )

        if shape == "timer-signal":
            self._send_keyed_signal_with_probes(wf_id, f"sig-{wf_id}")
        elif shape == "update-race":
            self._send_keyed_updates_with_probes(wf_id)
        elif shape == "cancel-abandon":
            # The cancellation is meant for a run with two open activities. On a
            # small machine the workers can be some seconds behind.
            waiting_since = time.monotonic()
            while time.monotonic() - waiting_since < WORKFLOW_TASK_SECONDS:
                evs = self._fetch_history(wf_id, rec.initial_run_id)
                if sum(1 for e in evs if e.get("event_type") == "ActivityScheduled") >= 2:
                    break
                time.sleep(0.05)
            self._call_retry_transient(
                "POST",
                f"/api/workflows/{wf_id}/cancel",
                {"reason": "soak cooperative cancel", "cleanup_timeout_seconds": 60},
            )

    def _heartbeat_worker(self, worker_id: str) -> None:
        now = time.monotonic()
        with self.worker_tokens_lock:
            tok = self.worker_tokens.get(worker_id)
            last = self.worker_last_hb.get(worker_id, 0.0)
        if not tok or now - last < 5.0:
            return
        status, _ = self.client.call(
            "POST",
            "/api/worker/heartbeat",
            {"worker_id": worker_id, "registration_token": tok},
            worker=True,
        )
        if status == 200:
            with self.worker_tokens_lock:
                self.worker_last_hb[worker_id] = time.monotonic()
        elif status == 409:
            self._register_worker(worker_id)

    def _worker_loop(self, kind: str, worker_id: str, seed_offset: int) -> None:
        rng = _DeterministicRng(self.seed + seed_offset)
        self._register_worker(worker_id)
        while not self.stop_workers.is_set():
            self._heartbeat_worker(worker_id)
            did_work = (
                self._workflow_step(worker_id, rng)
                if kind == "workflow"
                else self._activity_step(worker_id, rng)
            )
            if not did_work:
                time.sleep(0.02)

    def _sample_all_container_memory(self) -> None:
        for ref in self.restart_containers:
            mem = sample_container_memory_mb(ref)
            if mem is not None:
                self.client.metrics.record_memory_mb(ref, mem)

    def _wait_all_replicas_ready(self, timeout_seconds: float = 30.0) -> None:
        deadline = time.monotonic() + timeout_seconds
        while time.monotonic() < deadline:
            if all(self.client.call_url(url, "GET", "/api/ready")[0] == 200 for url in self.client.base_urls):
                return
            time.sleep(0.25)

    def _perform_server_restart(self) -> None:
        assert self.restart_containers
        target = self.restart_containers[self._restart_idx % len(self.restart_containers)]
        self._restart_idx += 1
        self._sample_all_container_memory()
        with self.client.metrics.lock:
            self.client.metrics.in_restart_window = True
        restart_server_container(target)
        self._wait_all_replicas_ready(30.0)
        with self.client.metrics.lock:
            self.client.metrics.in_restart_window = False
            self.client.metrics.server_restarts += 1
        self._sample_all_container_memory()

    def _chaos_loop(self, worker_ids: list[str]) -> None:
        rng = _DeterministicRng(self.seed ^ 0xCAFE)
        last_churn = time.monotonic()
        last_restart = time.monotonic()
        last_mem = time.monotonic()
        while not self.stop_launching.is_set():
            now = time.monotonic()
            if self.worker_churn_seconds > 0 and now - last_churn >= self.worker_churn_seconds:
                if self._register_worker(rng.pick(worker_ids)):
                    with self.client.metrics.lock:
                        self.client.metrics.worker_rotations += 1
                last_churn = now
            if self.restart_containers and self.restart_interval > 0 and now - last_restart >= self.restart_interval:
                self._perform_server_restart()
                last_restart = time.monotonic()
            if self.restart_containers and now - last_mem >= 5.0:
                self._sample_all_container_memory()
                last_mem = now
            time.sleep(0.1)

    def _run_launchers(self) -> None:
        end_launch = time.monotonic() + self.duration_seconds
        launch_lock = threading.Lock()
        launch_idx = [0]
        launch_rng = _DeterministicRng(self.seed)

        def _launcher_loop() -> None:
            while time.monotonic() < end_launch:
                with launch_lock:
                    idx = launch_idx[0]
                    launch_idx[0] += 1
                    shape = (
                        self.shapes[idx % len(self.shapes)]
                        if idx < len(self.shapes)
                        else launch_rng.pick(self.shapes)
                    )
                self._launch_one(idx, shape)
                time.sleep(0.05)

        launchers = [threading.Thread(target=_launcher_loop, daemon=True) for _ in range(max(1, self.concurrency))]
        for t in launchers:
            t.start()
        for t in launchers:
            t.join()

    def _is_record_drained(self, rec: RunRecord) -> bool:
        st, desc = self.client.call("GET", f"/api/workflows/{rec.workflow_id}")
        if st != 200 or not isinstance(desc, dict) or desc.get("status") != rec.expected_status:
            return False
        if rec.shape != "cancel-abandon":
            return True
        evs = self._fetch_history(rec.workflow_id, desc["run_id"])
        cancel_idx = next((i for i, e in enumerate(evs) if e.get("event_type") == "WorkflowCancelled"), None)
        return cancel_idx is not None and any(e.get("event_type") == "ActivityCompleted" for e in evs[cancel_idx + 1 :])

    def _drain_records(self) -> list[RunRecord]:
        drain_deadline = time.monotonic() + self.drain_seconds
        pending = list(self.records)
        while pending and time.monotonic() < drain_deadline:
            still_pending: list[RunRecord] = []
            for rec in pending:
                if self._is_record_drained(rec):
                    with self.client.metrics.lock:
                        self.client.metrics.completed_by_shape[rec.shape] = (
                            self.client.metrics.completed_by_shape.get(rec.shape, 0) + 1
                        )
                else:
                    still_pending.append(rec)
            pending = still_pending
            if pending:
                time.sleep(0.15)
        return pending

    def _collect_run_ids(self, workflow_id: str, initial_run_id: str, final_run_id: str) -> list[str]:
        run_ids: list[str] = []
        st_runs, runs_body = self.client.call("GET", f"/api/workflows/{workflow_id}/runs")
        if st_runs == 200 and isinstance(runs_body, dict):
            for item in runs_body.get("runs") or runs_body.get("data") or []:
                rid = str(item["run_id"]) if isinstance(item, dict) and item.get("run_id") else ""
                if rid and rid not in run_ids:
                    run_ids.append(rid)
        if not run_ids:
            run_ids = [final_run_id]
            if initial_run_id != final_run_id:
                run_ids.insert(0, initial_run_id)
        elif final_run_id not in run_ids:
            run_ids.append(final_run_id)
        return run_ids

    def _record_run_trace(
        self,
        workflow_id: str,
        run_id: str,
        events: list[dict[str, Any]],
        *,
        allow_abandoned_post_cancel: bool = False,
    ) -> None:
        if not self.record_trace:
            return
        self.trace_recorder.record_run_history(
            workflow_id,
            run_id,
            events,
            allow_abandoned_post_cancel=allow_abandoned_post_cancel,
        )
        self.trace_recorder.record_receipt_close(workflow_id)

    def _audit_child_runs(self, events: list[dict[str, Any]]) -> tuple[int, list[str]]:
        audited = 0
        violations: list[str] = []
        for ev in events:
            if ev.get("event_type") != "ChildRunCompleted":
                continue
            p = ev.get("payload") or {}
            cwf = p.get("child_workflow_id") or p.get("child_workflow_instance_id")
            crid = p.get("child_workflow_run_id")
            if cwf and crid:
                cevs = self._fetch_history(str(cwf), str(crid))
                audited += 1
                self._record_run_trace(str(cwf), str(crid), cevs)
                violations.extend(audit_run_history(str(cwf), str(crid), cevs, expected_terminal="WorkflowCompleted"))
        return audited, violations

    def _audit_record(self, rec: RunRecord) -> tuple[int, list[str]]:
        st, desc = self.client.call("GET", f"/api/workflows/{rec.workflow_id}")
        if st != 200 or not isinstance(desc, dict):
            return 0, [f"{rec.workflow_id}: describe failed with HTTP {st}"]
        final_run_id = str(desc.get("run_id") or rec.initial_run_id)
        audited = 0
        violations: list[str] = []
        for rid in self._collect_run_ids(rec.workflow_id, rec.initial_run_id, final_run_id):
            evs = self._fetch_history(rec.workflow_id, rid)
            audited += 1
            is_final = rid == final_run_id
            if not is_final:
                exp_term = "WorkflowContinuedAsNew"
            elif rec.shape == "cancel-abandon":
                exp_term = "WorkflowCancelled"
            else:
                exp_term = "WorkflowCompleted"
            allow_abandoned = rec.shape == "cancel-abandon" and is_final
            self._record_run_trace(
                rec.workflow_id,
                rid,
                evs,
                allow_abandoned_post_cancel=allow_abandoned,
            )
            violations.extend(
                audit_run_history(
                    rec.workflow_id,
                    rid,
                    evs,
                    expected_terminal=exp_term,
                    expect_abandoned_post_cancel=allow_abandoned,
                    min_updates_applied=(2 if rec.shape == "update-race" and is_final else 0),
                )
            )
            child_count, child_violations = self._audit_child_runs(evs)
            audited += child_count
            violations.extend(child_violations)
        return audited, violations

    def _format_undrained(self, rec: RunRecord) -> str:
        st_p, desc_p = self.client.call("GET", f"/api/workflows/{rec.workflow_id}")
        rid_p = desc_p.get("run_id") if isinstance(desc_p, dict) else rec.initial_run_id
        evs_p = self._fetch_history(rec.workflow_id, str(rid_p)) if rid_p else []
        tail_types = [e.get("event_type") for e in evs_p[-6:]]
        status_p = desc_p.get("status") if isinstance(desc_p, dict) else f"http-{st_p}"
        return (
            f"{rec.workflow_id} ({rec.shape}): did not reach {rec.expected_status} within {self.drain_seconds}s drain "
            f"(status={status_p}, events={len(evs_p)}, tail={tail_types})"
        )

    def _check_memory_bounds(self) -> list[str]:
        self._sample_all_container_memory()
        if self.max_server_memory_mb is None:
            return []
        return [
            f"container {ref}: peak memory {peak_mb:.1f} MiB exceeded limit {self.max_server_memory_mb:.1f} MiB"
            for ref, peak_mb in sorted(self.client.metrics.peak_memory_mb.items())
            if peak_mb > self.max_server_memory_mb
        ]

    def _check_replica_health(self) -> tuple[int, int, dict[str, dict[str, int]], list[str]]:
        replica_health: dict[str, dict[str, int]] = {}
        health_status = 200
        ready_status = 200
        violations: list[str] = []
        for url in self.client.base_urls:
            h_st, _ = self.client.call_url(url, "GET", "/api/health")
            r_st, _ = self.client.call_url(url, "GET", "/api/ready")
            replica_health[url] = {"health": h_st, "ready": r_st}
            if h_st != 200:
                health_status = h_st
                violations.append(f"{url}/api/health returned HTTP {h_st}")
            if r_st != 200:
                ready_status = r_st
                violations.append(f"{url}/api/ready returned HTTP {r_st}")
        return health_status, ready_status, replica_health, violations

    def _check_absent_worker(self) -> list[str]:
        """The tasks of the worker that is away must not keep the others from theirs."""
        if not self.absent_tasks:
            return []
        others = [rec for rec in self.records if rec.shape != ABSENT_SHAPE]
        waiting = len(self.records) - len(others)
        if waiting < self.absent_tasks:
            return [f"only {waiting} of {self.absent_tasks} runs for the absent worker started"]
        if not any(self._is_record_drained(rec) for rec in others[:20]):
            return [f"no run ended while {waiting} tasks of an absent worker waited in the queue"]
        return []

    def _check_shapes(self) -> list[str]:
        """A shape of which no run completes is a fault of its own, and named first."""
        metrics = self.client.metrics
        return [
            f"none of the {metrics.started_by_shape.get(shape, 0)} {shape} runs completed"
            for shape in self.shapes
            if not metrics.completed_by_shape.get(shape)
        ]

    def run(self) -> dict[str, Any]:
        wf_workers = [f"soak-wf-{i}" for i in range(max(2, self.concurrency))]
        act_workers = [f"soak-act-{i}" for i in range(max(4, self.concurrency * 2))]
        threads: list[threading.Thread] = []
        for idx, wid in enumerate(wf_workers):
            threads.append(threading.Thread(target=self._worker_loop, args=("workflow", wid, 100 + idx), daemon=True))
        for idx, wid in enumerate(act_workers):
            threads.append(threading.Thread(target=self._worker_loop, args=("activity", wid, 200 + idx), daemon=True))
        for idx in range(self.absent_tasks):
            self._launch_one(idx, ABSENT_SHAPE)
        for t in threads:
            t.start()

        chaos = threading.Thread(target=self._chaos_loop, args=(wf_workers + act_workers,), daemon=True)
        chaos.start()
        self._run_launchers()
        self.stop_launching.set()
        chaos.join(timeout=10.0)
        starved = self._check_absent_worker()
        if self.absent_tasks:
            absent = threading.Thread(target=self._worker_loop, args=("workflow", ABSENT_WORKER, 300), daemon=True)
            absent.start()
            threads.append(absent)

        if self.client.metrics.server_restarts > 0:
            for wid in wf_workers + act_workers:
                self._register_worker(wid)

        pending = self._drain_records()
        self.stop_workers.set()
        for t in threads:
            t.join(timeout=3.0)

        violations = (
            self._check_shapes()
            + list(self.client.metrics.unexpected_5xx)
            + list(self.client.metrics.registration_errors)
            + list(self.client.metrics.receipt_violations)
            + self.client.metrics.slow_answers()
            + starved
            + [self._format_undrained(rec) for rec in pending]
        )

        audited_runs = 0
        for rec in self.records:
            count, rec_violations = self._audit_record(rec)
            audited_runs += count
            violations.extend(rec_violations)

        violations.extend(self._check_memory_bounds())
        health_status, ready_status, replica_health, health_violations = self._check_replica_health()
        violations.extend(health_violations)

        return {
            "passed": len(violations) == 0,
            "seed": self.seed,
            "replicas": len(self.client.base_urls),
            "duration_seconds": self.duration_seconds,
            "shapes": list(self.shapes),
            "workflows_started": len(self.records),
            "workflows_completed": len(self.records) - len(pending),
            "audited_runs": audited_runs,
            "started_by_shape": dict(self.client.metrics.started_by_shape),
            "completed_by_shape": dict(self.client.metrics.completed_by_shape),
            "answer_seconds": {
                kind: {"p50": percentile(times, 0.50), "p99": percentile(times, 0.99)}
                for kind, times in self.client.metrics.answer_times.items()
            },
            "peak_server_memory_mb": dict(self.client.metrics.peak_memory_mb),
            "chaos": {
                "worker_rotations": self.client.metrics.worker_rotations,
                "duplicate_probes": self.client.metrics.duplicate_probes,
                "conflict_probes": self.client.metrics.conflict_probes,
                "server_restarts": self.client.metrics.server_restarts,
            },
            "health_status": health_status,
            "ready_status": ready_status,
            "replica_health": replica_health,
            "violation_count": len(violations),
            "violations": violations,
        }


def parse_container_list(value: str) -> tuple[str, ...]:
    items = [part.strip() for part in value.split(",") if part.strip()]
    return tuple(container_reference(item) for item in items)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Multi-shape soak & chaos harness for Durable Workflow Server")
    parser.add_argument("--base-url", default=os.environ.get("DW_SOAK_BASE_URL", "http://127.0.0.1:8080"))
    parser.add_argument(
        "--base-urls",
        default=os.environ.get("DW_SOAK_BASE_URLS", ""),
        help="Optional comma-separated replica URLs (overrides --base-url when set)",
    )
    parser.add_argument("--token", default=os.environ.get("DW_SOAK_TOKEN", "test-token"))
    parser.add_argument("--namespace", default=os.environ.get("DW_SOAK_NAMESPACE", "default"))
    parser.add_argument("--queue", default=os.environ.get("DW_SOAK_QUEUE", "soak-chaos"))
    parser.add_argument("--shapes", default=",".join(ALL_SHAPES))
    parser.add_argument("--duration-seconds", type=float, default=30.0)
    parser.add_argument("--drain-seconds", type=float, default=45.0)
    parser.add_argument("--concurrency", type=int, default=4)
    parser.add_argument("--chaos-worker-churn", type=float, default=3.0)
    parser.add_argument("--chaos-duplicate-rate", type=float, default=0.25)
    parser.add_argument(
        "--chaos-restart-container",
        type=container_reference,
        default=None,
        help="Optional Docker container ID/name to SIGKILL and restart during the soak",
    )
    parser.add_argument(
        "--chaos-restart-containers",
        type=parse_container_list,
        default=(),
        help="Optional comma-separated Docker container IDs/names to rolling-restart one at a time",
    )
    parser.add_argument("--chaos-restart-interval", type=float, default=20.0)
    parser.add_argument(
        "--max-server-memory-mb",
        type=float,
        default=None,
        help="Optional peak container memory ceiling in MiB for monitored server containers",
    )
    parser.add_argument(
        "--absent-worker-tasks",
        type=int,
        default=150,
        help="Runs that wait in the same queue, before all others, for a worker that comes after the launches",
    )
    parser.add_argument("--seed", type=int, default=1850)
    parser.add_argument(
        "--write-summary",
        action="store_true",
        help="Write report JSON to build/perf/soak-chaos-summary.json",
    )
    parser.add_argument(
        "--trace-name",
        default="",
        help="Optional filename (*.trace) under build/soak-chaos/ for a Lean trace_check log",
    )
    return parser.parse_args(argv)


def _write_trace_file(trace_name: str, lines: list[str]) -> None:
    if not TRACE_FILENAME.fullmatch(trace_name):
        raise ValueError(f"invalid trace filename: {trace_name!r}")
    root = TRACE_DIRECTORY.resolve()
    root.mkdir(parents=True, exist_ok=True)
    target = (root / trace_name).resolve()
    if not target.is_relative_to(root):
        raise ValueError(f"trace path escapes {root}: {trace_name!r}")
    content = "\n".join(lines) + ("\n" if lines else "")
    target.write_text(content, encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    shapes = tuple(s.strip() for s in args.shapes.split(",") if s.strip())
    unknown = [s for s in shapes if s not in ALL_SHAPES]
    if unknown:
        print(f"unknown shapes: {unknown} (valid: {ALL_SHAPES})", file=sys.stderr)
        return 2

    trace_name = args.trace_name.strip()
    if trace_name and not TRACE_FILENAME.fullmatch(trace_name):
        print(f"invalid --trace-name: {trace_name!r}", file=sys.stderr)
        return 2

    target_urls = args.base_urls.strip() or args.base_url
    metrics = SoakMetrics()
    client = ServerClient(target_urls, args.token, args.namespace, metrics)
    runner = SoakRunner(
        client=client,
        queue=args.queue,
        shapes=shapes,
        duration_seconds=args.duration_seconds,
        drain_seconds=args.drain_seconds,
        concurrency=args.concurrency,
        worker_churn_seconds=args.chaos_worker_churn,
        duplicate_rate=args.chaos_duplicate_rate,
        restart_container=args.chaos_restart_container,
        restart_containers=args.chaos_restart_containers,
        restart_interval=args.chaos_restart_interval,
        max_server_memory_mb=args.max_server_memory_mb,
        seed=args.seed,
        absent_tasks=max(0, args.absent_worker_tasks),
    )
    runner.record_trace = bool(trace_name)
    report = runner.run()
    if trace_name:
        _write_trace_file(trace_name, runner._trace_lines)
    rendered = json.dumps(report, indent=2, sort_keys=True)
    if args.write_summary:
        OUTPUT_DIRECTORY.mkdir(parents=True, exist_ok=True)
        (OUTPUT_DIRECTORY / "soak-chaos-summary.json").write_text(rendered + "\n", encoding="utf-8")
    print(rendered)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
