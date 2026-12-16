"""Unit tests for the multi-shape soak & chaos harness (scripts/perf/soak_chaos.py)."""

from __future__ import annotations

import importlib.util
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / "scripts" / "perf" / "soak_chaos.py"


def load_module():
    spec = importlib.util.spec_from_file_location("soak_chaos", SCRIPT)
    assert spec is not None
    assert spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["soak_chaos"] = mod
    spec.loader.exec_module(mod)
    return mod


SOAK = load_module()


class AvroCodecTests(unittest.TestCase):
    def test_round_trips_protocol_values(self) -> None:
        samples = [
            None,
            True,
            False,
            0,
            1,
            -1,
            64,
            -65,
            2**53 + 1,
            -(2**63),
            2**63 - 1,
            "",
            "héllo 日本語",
            [],
            [None, True, 42, "ok", ["nested"]],
            {"b": 1, "a": "two"},
        ]
        for value in samples:
            blob = SOAK.avro_encode(value)
            self.assertEqual(SOAK.avro_decode(blob), value, f"round-trip failed for {value!r}")


class AuditHistoryTests(unittest.TestCase):
    def test_valid_completed_history_passes(self) -> None:
        events = [
            {"sequence": 1, "event_type": "WorkflowStarted", "payload": {}},
            {"sequence": 2, "event_type": "ActivityScheduled", "payload": {}},
            {"sequence": 3, "event_type": "ActivityCompleted", "payload": {"activity_attempt_id": "a1"}},
            {"sequence": 4, "event_type": "WorkflowCompleted", "payload": {}},
        ]
        self.assertEqual(
            SOAK.audit_run_history("wf1", "r1", events, expected_terminal="WorkflowCompleted"),
            [],
        )

    def test_detects_sequence_gap(self) -> None:
        events = [
            {"sequence": 1, "event_type": "WorkflowStarted", "payload": {}},
            {"sequence": 3, "event_type": "WorkflowCompleted", "payload": {}},
        ]
        violations = SOAK.audit_run_history("wf1", "r1", events, expected_terminal="WorkflowCompleted")
        self.assertTrue(any("non-contiguous sequence" in v for v in violations), violations)

    def test_detects_duplicate_attempt_settlement(self) -> None:
        events = [
            {"sequence": 1, "event_type": "WorkflowStarted", "payload": {}},
            {"sequence": 2, "event_type": "ActivityCompleted", "payload": {"activity_attempt_id": "dup"}},
            {"sequence": 3, "event_type": "ActivityCompleted", "payload": {"activity_attempt_id": "dup"}},
            {"sequence": 4, "event_type": "WorkflowCompleted", "payload": {}},
        ]
        violations = SOAK.audit_run_history("wf1", "r1", events, expected_terminal="WorkflowCompleted")
        self.assertTrue(any("duplicate settlement" in v for v in violations), violations)

    def test_detects_multiple_terminal_events(self) -> None:
        events = [
            {"sequence": 1, "event_type": "WorkflowStarted", "payload": {}},
            {"sequence": 2, "event_type": "WorkflowCompleted", "payload": {}},
            {"sequence": 3, "event_type": "WorkflowCancelled", "payload": {}},
        ]
        violations = SOAK.audit_run_history("wf1", "r1", events, expected_terminal="WorkflowCompleted")
        self.assertTrue(any("expected exactly 1 terminal event" in v for v in violations), violations)

    def test_validates_abandoned_post_cancel_completion(self) -> None:
        ok_events = [
            {"sequence": 1, "event_type": "WorkflowStarted", "payload": {}},
            {"sequence": 2, "event_type": "ActivityCancelled", "payload": {}},
            {"sequence": 3, "event_type": "WorkflowCancelled", "payload": {}},
            {"sequence": 4, "event_type": "ActivityCompleted", "payload": {"activity_attempt_id": "ab1"}},
        ]
        self.assertEqual(
            SOAK.audit_run_history(
                "wf-ab",
                "r1",
                ok_events,
                expected_terminal="WorkflowCancelled",
                expect_abandoned_post_cancel=True,
            ),
            [],
        )
        missing_abandoned = ok_events[:3]
        violations = SOAK.audit_run_history(
            "wf-ab",
            "r1",
            missing_abandoned,
            expected_terminal="WorkflowCancelled",
            expect_abandoned_post_cancel=True,
        )
        self.assertTrue(any("missing post-WorkflowCancelled" in v for v in violations), violations)


class ContainerValidationTests(unittest.TestCase):
    def test_accepts_valid_docker_container_names(self) -> None:
        self.assertEqual(SOAK.container_reference("dw-server_1.prod"), "dw-server_1.prod")

    def test_rejects_shell_metacharacters_and_options(self) -> None:
        for bad in ("--help", "-v", "srv; rm -rf /", "srv && id", ""):
            with self.assertRaises(SOAK.argparse.ArgumentTypeError):
                SOAK.container_reference(bad)


if __name__ == "__main__":
    unittest.main()
