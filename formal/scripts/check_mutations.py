#!/usr/bin/env python3
"""Mutation checks for the Lean 4 formal models and conformance vectors (Server #1961).

Applies targeted mutations that weaken codec refusal checks or lease authority
and fencing guards inside an isolated temporary copy of `formal/`, then verifies
that either Lean proof checking (`lake build` with warnings/sorry forbidden) or
conformance vector generation (`lake exe vectors <suite>` + diff against the
checked-in vector file) kills every mutant.

Standard library only.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

FORMAL_DIR = Path(__file__).resolve().parents[1]

WARNING_OR_SORRY = re.compile(r"declaration uses 'sorry'|warning:", re.IGNORECASE)


@dataclass(frozen=True)
class Mutant:
    name: str
    rel_path: str
    old: str
    new: str
    vector_suite: str
    vector_file: str
    description: str


MUTANTS: tuple[Mutant, ...] = (
    Mutant(
        name="codec-trailing-bytes",
        rel_path="DurableWorkflow/Codec/Value.lean",
        old="    | some (v, []) => some v",
        new="    | some (v, _) => some v",
        vector_suite="codec",
        vector_file="vectors/codec-value-v1.json",
        description="accept trailing bytes after an Avro Value datum",
    ),
    Mutant(
        name="codec-bad-header",
        rel_path="DurableWorkflow/Codec/Value.lean",
        old="  if frame.take 10 = marker ++ fingerprint then",
        new="  if frame.length ≥ 10 then",
        vector_suite="codec",
        vector_file="vectors/codec-value-v1.json",
        description="ignore single-object marker and schema fingerprint",
    ),
    Mutant(
        name="codec-non-finite-double",
        rel_path="DurableWorkflow/Codec/Value.lean",
        old="        | some (bits, r) => if finiteDouble bits then some (.double bits, r) else none",
        new="        | some (bits, r) => some (.double bits, r)",
        vector_suite="codec",
        vector_file="vectors/codec-value-v1.json",
        description="accept NaN and infinite IEEE 754 doubles",
    ),
    Mutant(
        name="codec-truncated-bytes",
        rel_path="DurableWorkflow/Codec/Primitives.lean",
        old="  | some (n, rest) => if n ≤ rest.length then some (rest.take n, rest.drop n) else none",
        new="  | some (n, rest) => some (rest.take n, rest.drop n)",
        vector_suite="codec",
        vector_file="vectors/codec-value-v1.json",
        description="accept truncated length-prefixed bytes/strings",
    ),
    Mutant(
        name="codec-duplicate-map-key",
        rel_path="DurableWorkflow/Codec/AvroJson.lean",
        old="    if key ∈ seen then .error .duplicateMapKey",
        new="    if false then .error .duplicateMapKey",
        vector_suite="codec",
        vector_file="vectors/codec-value-v1.json",
        description="accept duplicate map keys in Avro JSON",
    ),
    Mutant(
        name="codec-depth-limit",
        rel_path="DurableWorkflow/Codec/AvroJson.lean",
        old="def maxDepth : Nat := 64",
        new="def maxDepth : Nat := 128",
        vector_suite="codec",
        vector_file="vectors/codec-value-v1.json",
        description="weaken Avro JSON nesting depth limit",
    ),
    Mutant(
        name="codec-value-budget",
        rel_path="DurableWorkflow/Codec/AvroJson.lean",
        old="    else if budget = 0 then .error .valueLimit\n    else readValueMembers D depth (budget - 1) members",
        new="    else if false then .error .valueLimit\n    else readValueMembers D depth (budget - 1) members",
        vector_suite="codec",
        vector_file="vectors/codec-value-v1.json",
        description="drop Avro JSON value budget refusal",
    ),
    Mutant(
        name="codec-canonical-base64-pad-bits",
        rel_path="DurableWorkflow/Codec/Json.lean",
        old="      if d2 % 4 ≠ 0 then none",
        new="      if false then none",
        vector_suite="codec",
        vector_file="vectors/codec-value-v1.json",
        description="accept non-zero trailing pad bits in strict base64",
    ),
    Mutant(
        name="lease-only-holder-acts",
        rel_path="DurableWorkflow/Lease/Model.lean",
        old="  else if l.owner ≠ c.owner then some .ownerMismatch",
        new="  else if false then some .ownerMismatch",
        vector_suite="lease",
        vector_file="vectors/lease-v1.json",
        description="drop lease owner check (only_holder_acts)",
    ),
    Mutant(
        name="lease-rotated-token",
        rel_path="DurableWorkflow/Lease/Model.lean",
        old="  else if (s.workers c.owner).map (·.token) ≠ some c.token && !t.claimedBy c.token then some .credentialMismatch",
        new="  else if false then some .credentialMismatch",
        vector_suite="lease",
        vector_file="vectors/lease-v1.json",
        description="drop registration token check (rotated_token_refused)",
    ),
    Mutant(
        name="lease-claiming-token-only-for-activities",
        rel_path="DurableWorkflow/Lease/Model.lean",
        old="  | .leased l => t.kind == .activity && l.token == token",
        new="  | .leased l => l.token == token",
        vector_suite="lease",
        vector_file="vectors/lease-v1.json",
        description="let a replaced token act on a workflow task (rotated_token_refused_unless_activity)",
    ),
    Mutant(
        name="lease-claiming-token-only-its-attempt",
        rel_path="DurableWorkflow/Lease/Model.lean",
        old="  | .leased l => t.kind == .activity && l.token == token",
        new="  | .leased _ => t.kind == .activity",
        vector_suite="lease",
        vector_file="vectors/lease-v1.json",
        description="let any token act on an activity attempt (rotated_token_refused)",
    ),
    Mutant(
        name="lease-registration-keeps-the-attempt",
        rel_path="DurableWorkflow/Lease/Model.lean",
        old="  | .leased l => if t.kind = .workflow ∧ l.owner = w then loseLease t else t",
        new="  | .leased l => if l.owner = w then loseLease t else t",
        vector_suite="lease",
        vector_file="vectors/lease-v1.json",
        description="take a live activity attempt back at registration (claimed_attempt_survives_registration)",
    ),
    Mutant(
        name="lease-closed-run",
        rel_path="DurableWorkflow/Lease/Model.lean",
        old="  if !t.runAllows s.run then some .runClosed",
        new="  if false then some .runClosed",
        vector_suite="lease",
        vector_file="vectors/lease-v1.json",
        description="drop closed-run fence (closed_run_never_settles)",
    ),
    Mutant(
        name="lease-expired-fence",
        rel_path="DurableWorkflow/Lease/Model.lean",
        old="  else if s.clock ≥ l.expires then some .leaseExpired",
        new="  else if false then some .leaseExpired",
        vector_suite="lease",
        vector_file="vectors/lease-v1.json",
        description="drop lease expiration check (expired_lease_refused)",
    ),
    Mutant(
        name="lease-attempt-fence",
        rel_path="DurableWorkflow/Lease/Model.lean",
        old="  else if l.attempt ≠ c.attempt then some .attemptMismatch",
        new="  else if false then some .attemptMismatch",
        vector_suite="lease",
        vector_file="vectors/lease-v1.json",
        description="drop attempt number check (stale_attempt_refused)",
    ),
    Mutant(
        name="lease-retry-policy",
        rel_path="DurableWorkflow/Lease/Model.lean",
        old="  t.kind == .workflow || t.retryable",
        new="  true",
        vector_suite="lease",
        vector_file="vectors/lease-v1.json",
        description="retry a lost attempt whatever the policy says (spent_attempt_never_redelivered)",
    ),
    Mutant(
        name="history-signal-behind-selection",
        rel_path="DurableWorkflow/History/Model.lean",
        old="        if resolvedSeq > cut then\n          -- Server #1875: release stale signal claim back to ready, keeping signal received.",
        new="        if false then\n          -- Server #1875: release stale signal claim back to ready, keeping signal received.",
        vector_suite="history",
        vector_file="vectors/history-v1.json",
        description="drop Server #1875 signal-behind-selection claim-cut fence",
    ),
    Mutant(
        name="history-update-behind-wake",
        rel_path="DurableWorkflow/History/Model.lean",
        old="        if resolvedSeq > cut then\n          -- Server #1811: release stale update claim back to ready.",
        new="        if false then\n          -- Server #1811: release stale update claim back to ready.",
        vector_suite="history",
        vector_file="vectors/history-v1.json",
        description="drop Server #1811 update-behind-wake claim-cut fence",
    ),
    Mutant(
        name="lease-ext-cleanup-sweep-denies-abandon",
        rel_path="DurableWorkflow/Lease/Extended.lean",
        old="  | .cooperativelyCancelled => true",
        new="  | .cooperativelyCancelled | .cleanupTimedOut => true",
        vector_suite="lease-extended",
        vector_file="vectors/lease-extended-v1.json",
        description="erroneously grant abandon authority after cleanup deadline sweep",
    ),
    Mutant(
        name="lease-ext-deregistration-keeps-leftovers",
        rel_path="DurableWorkflow/Lease/Extended.lean",
        old="    if l.owner = w ∧ (t.kind ≠ .activity ∨ some l.token = ending) then",
        new="    if l.owner = w then",
        vector_suite="lease-extended",
        vector_file="vectors/lease-extended-v1.json",
        description="end an earlier registration's attempt at deregistration (leftover_attempt_kept)",
    ),
    Mutant(
        name="lease-ext-closed-session-stays-closed",
        rel_path="DurableWorkflow/Lease/Extended.lean",
        old="      match cur with\n      | some .closed => (s, .refused \"session_closed\")",
        new="      match cur with\n      | some .closed => ({ s with sessions := setSession s.sessions sid (.active w (s.clock + leaseSeconds) (s.clock + ttlSeconds)) }, .sessionReacquired)",
        vector_suite="lease-extended",
        vector_file="vectors/lease-extended-v1.json",
        description="allow reacquiring a permanently closed worker session",
    ),
)


def run_cmd(cmd: list[str], cwd: Path, env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        text=True,
        capture_output=True,
        check=False,
    )


def build_env() -> dict[str, str]:
    env = os.environ.copy()
    elan_bin = str(Path.home() / ".elan" / "bin")
    if elan_bin not in env.get("PATH", "").split(os.pathsep):
        env["PATH"] = f"{elan_bin}{os.pathsep}{env.get('PATH', '')}"
    return env


def copy_formal_workspace(src: Path, dst: Path) -> None:
    def ignore(_dir: str, names: list[str]) -> set[str]:
        # Skip nested elan tarball download dir used in CI if present.
        return {"elan"} if Path(_dir).name == ".lake" and "elan" in names else set()

    shutil.copytree(src, dst, ignore=ignore, symlinks=True)


def run_mutant(mutant: Mutant, baseline_dir: Path, env: dict[str, str]) -> tuple[bool, str]:
    with tempfile.TemporaryDirectory(prefix=f"dw-mutant-{mutant.name}-") as tmp:
        work = Path(tmp) / "formal"
        copy_formal_workspace(baseline_dir, work)

        target = work / mutant.rel_path
        original = target.read_text(encoding="utf-8")
        occurrences = original.count(mutant.old)
        if occurrences != 1:
            return False, f"invalid mutant: expected 1 match for pattern in {mutant.rel_path}, found {occurrences}"
        target.write_text(original.replace(mutant.old, mutant.new, 1), encoding="utf-8")

        build = run_cmd(["lake", "build"], work, env)
        combined = build.stdout + "\n" + build.stderr
        if build.returncode != 0:
            return True, "killed by lake build (proof/type error)"
        if WARNING_OR_SORRY.search(combined):
            return True, "killed by lake build (warning/sorry)"

        vec = run_cmd(["lake", "exe", "vectors", mutant.vector_suite], work, env)
        if vec.returncode != 0:
            return True, f"killed by vectors selfCheck ({vec.stderr.strip() or 'exit ' + str(vec.returncode)})"

        expected = (work / mutant.vector_file).read_text(encoding="utf-8")
        if vec.stdout != expected:
            return True, f"killed by vector diff ({mutant.vector_file})"

        return False, "SURVIVED (lake build, selfCheck, and vector diff all passed)"


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Run Lean formal model mutation checks.")
    parser.add_argument(
        "--mutant",
        action="append",
        dest="mutants",
        help="Run only the named mutant(s). May be repeated.",
    )
    parser.add_argument(
        "--list",
        action="store_true",
        help="List all configured mutants and exit.",
    )
    args = parser.parse_args(argv)

    if args.list:
        for m in MUTANTS:
            print(f"{m.name:34s} {m.rel_path} — {m.description}")
        return 0

    selected = list(MUTANTS)
    if args.mutants:
        wanted = set(args.mutants)
        known = {m.name for m in MUTANTS}
        unknown = sorted(wanted - known)
        if unknown:
            print(f"error: unknown mutant(s): {', '.join(unknown)}", file=sys.stderr)
            return 2
        selected = [m for m in MUTANTS if m.name in wanted]

    env = build_env()

    # Ensure the baseline build is warm before copying.
    baseline_build = run_cmd(["lake", "build"], FORMAL_DIR, env)
    if baseline_build.returncode != 0:
        print("error: baseline `lake build` failed before running mutants:", file=sys.stderr)
        print(baseline_build.stdout, file=sys.stderr)
        print(baseline_build.stderr, file=sys.stderr)
        return 1

    start = time.monotonic()
    survived: list[str] = []
    for mutant in selected:
        t0 = time.monotonic()
        killed, detail = run_mutant(mutant, FORMAL_DIR, env)
        elapsed = time.monotonic() - t0
        status = "PASS" if killed else "FAIL"
        print(f"[{status}] {mutant.name:34s} ({elapsed:4.1f}s) {detail}")
        if not killed:
            survived.append(mutant.name)

    total = time.monotonic() - start
    print(
        f"\nMutation check summary: {len(selected) - len(survived)}/{len(selected)} mutants killed in {total:.1f}s."
    )
    if survived:
        print(f"Surviving or invalid mutants: {', '.join(survived)}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
