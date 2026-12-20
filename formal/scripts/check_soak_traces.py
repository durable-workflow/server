#!/usr/bin/env python3
"""Replay every *-soak.trace file in a directory through `lake exe trace_check`."""
from __future__ import annotations

import pathlib
import subprocess
import sys


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: check_soak_traces.py <soak-dir>", file=sys.stderr)
        return 2
    soak_dir = pathlib.Path(sys.argv[1]).resolve()
    formal_dir = pathlib.Path(__file__).resolve().parent.parent
    traces = sorted(soak_dir.glob("*-soak.trace"))
    if not traces:
        print(f"No soak trace files found under {soak_dir}")
        return 0
    subprocess.run(["lake", "build", "trace_check"], cwd=formal_dir, check=True)
    for trace in traces:
        print(f"Checking {trace} with Lean trace_check...")
        subprocess.run(
            ["lake", "exe", "trace_check", "--require-all-models", str(trace)],
            cwd=formal_dir,
            check=True,
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
