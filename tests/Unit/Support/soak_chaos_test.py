"""Unit tests for the multi-shape soak & chaos harness (scripts/perf/soak_chaos.py)."""

from __future__ import annotations

import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / "scripts" / "perf" / "soak_chaos.py"
REMOTE_SCRIPT = ROOT / "scripts" / "perf" / "vultr_soak_remote.py"
CONTROLLER = ROOT / "scripts" / "perf" / "run-vultr-soak-chaos.sh"


def load_module(name: str = "soak_chaos", path: Path = SCRIPT):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None
    assert spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


SOAK = load_module("soak_chaos", SCRIPT)
REMOTE = load_module("vultr_soak_remote", REMOTE_SCRIPT)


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
        self.assertEqual(
            SOAK.parse_container_list("dw-a, dw-b"),
            ("dw-a", "dw-b"),
        )

    def test_rejects_shell_metacharacters_and_options(self) -> None:
        for bad in ("--help", "-v", "srv; rm -rf /", "srv && id", ""):
            with self.assertRaises(SOAK.argparse.ArgumentTypeError):
                SOAK.container_reference(bad)


class MultiReplicaAndUpdateAuditTests(unittest.TestCase):
    def test_memory_parser_handles_docker_units(self) -> None:
        self.assertAlmostEqual(SOAK.parse_docker_memory_mb("42.5MiB / 7.7GiB"), 42.5)
        self.assertAlmostEqual(SOAK.parse_docker_memory_mb("1.5GiB / 8GiB"), 1536.0)
        self.assertAlmostEqual(SOAK.parse_docker_memory_mb("512KiB / 8GiB"), 0.5)
        self.assertIsNone(SOAK.parse_docker_memory_mb("-- / --"))

    def test_update_history_auditor_detects_duplicates_and_missing(self) -> None:
        ok = [
            {"sequence": 1, "event_type": "WorkflowStarted", "payload": {}},
            {"sequence": 2, "event_type": "UpdateAccepted", "payload": {"update_id": "u1"}},
            {"sequence": 3, "event_type": "UpdateApplied", "payload": {"update_id": "u1"}},
            {"sequence": 4, "event_type": "UpdateAccepted", "payload": {"update_id": "u2"}},
            {"sequence": 5, "event_type": "UpdateApplied", "payload": {"update_id": "u2"}},
            {"sequence": 6, "event_type": "WorkflowCompleted", "payload": {}},
        ]
        self.assertEqual(
            SOAK.audit_run_history("wf-u", "r1", ok, expected_terminal="WorkflowCompleted", min_updates_applied=2),
            [],
        )
        dup = list(ok[:5]) + [
            {"sequence": 6, "event_type": "UpdateApplied", "payload": {"update_id": "u2"}},
            {"sequence": 7, "event_type": "WorkflowCompleted", "payload": {}},
        ]
        violations = SOAK.audit_run_history("wf-u", "r1", dup, expected_terminal="WorkflowCompleted", min_updates_applied=2)
        self.assertTrue(any("duplicate UpdateApplied" in v for v in violations), violations)

    def test_server_client_round_robin_and_failover(self) -> None:
        metrics = SOAK.SoakMetrics()
        client = SOAK.ServerClient("http://127.0.0.1:18081,http://127.0.0.1:18082", "tok", "default", metrics)
        seen: list[str] = []

        def fake_http(method, url, headers, payload, timeout_seconds=15.0):
            seen.append(url)
            if ":18081" in url:
                raise ConnectionError("replica-1 killed")
            return 200, {"ok": True}

        with patch.object(SOAK, "http_json", side_effect=fake_http):
            st, body = client.call("GET", "/api/health")
            self.assertEqual(st, 200)
            self.assertEqual(body, {"ok": True})
        self.assertEqual(
            seen,
            ["http://127.0.0.1:18081/api/health", "http://127.0.0.1:18082/api/health"],
        )

    def test_a_history_is_read_to_its_last_page(self) -> None:
        class Client:
            def call(self, method: str, path: str, payload: object, worker: bool = False, unanswered=None) -> tuple[int, dict]:
                page = 2 if path.endswith("?next_page_token=a%2Bb") else 1
                return 200, {"events": [{"sequence": page}], "next_page_token": "a+b" if page == 1 else None}

        runner = SOAK.SoakRunner.__new__(SOAK.SoakRunner)
        runner.client = Client()
        self.assertEqual(runner._fetch_history("w", "r"), [{"sequence": 1}, {"sequence": 2}])

    def test_tasks_of_an_absent_worker_must_not_hold_up_the_others(self) -> None:
        def record(shape: str) -> object:
            return SOAK.RunRecord(workflow_id=shape, shape=shape, initial_run_id="r", expected_status="completed")

        runner = SOAK.SoakRunner.__new__(SOAK.SoakRunner)
        runner.absent_tasks = 2
        runner.records = [record("absent"), record("absent"), record("fanout")]
        for ended, expected in [(True, 0), (False, 1)]:
            with patch.object(runner, "_is_record_drained", return_value=ended):
                self.assertEqual(len(runner._check_absent_worker()), expected)
        runner.records.pop(0)
        self.assertIn("only 1 of 2", runner._check_absent_worker()[0])

    def test_a_shape_without_a_completed_run_fails(self) -> None:
        runner = SOAK.SoakRunner.__new__(SOAK.SoakRunner)
        runner.shapes = ["fanout", "update-race"]
        runner.client = Mock(metrics=SOAK.SoakMetrics(started_by_shape={"fanout": 3, "update-race": 2}, completed_by_shape={"fanout": 1}))
        self.assertEqual(runner._check_shapes(), ["none of the 2 update-race runs completed"])

    def test_an_activity_waits_for_a_cancellation_that_comes_late(self) -> None:
        clock = [0.0]
        runner = SOAK.SoakRunner.__new__(SOAK.SoakRunner)
        runner.stop_workers = Mock(is_set=Mock(return_value=False))
        runner.record_trace = False
        runner._get_token = lambda _worker: "token"
        runner.client = Mock(call=lambda *_args, **_options: (200, {"status": "cancelled" if clock[0] > 40 else "running"}))
        with (
            patch.object(SOAK.time, "monotonic", side_effect=lambda: clock[0]),
            patch.object(SOAK.time, "sleep", side_effect=lambda seconds: clock.__setitem__(0, clock[0] + seconds)),
        ):
            self.assertTrue(runner._wait_for_cancellation("run", "worker", "token", "task", "attempt"))
        self.assertGreater(clock[0], 40)

    def test_every_applied_update_gets_its_answer(self) -> None:
        def updates(kind: str, *ids: str) -> list[dict[str, object]]:
            return [{"event_type": kind, "payload": {"update_id": update_id}} for update_id in ids]

        def decided(**by_type: list[dict[str, object]]) -> list[tuple[object, object]]:
            commands = SOAK.SoakRunner._decide_update_race(by_type)
            return [(command["type"], command.get("update_id")) for command in commands]

        self.assertEqual(decided(), [("open_signal_wait", None)])
        self.assertEqual(decided(UpdateApplied=updates("UpdateApplied", "a")), [("complete_update", "a")])
        self.assertEqual(
            decided(UpdateApplied=updates("UpdateApplied", "a", "b"), UpdateCompleted=updates("UpdateCompleted", "a")),
            [("complete_update", "b"), ("complete_workflow", None)],
        )

    def test_a_replica_without_an_answer_is_noted(self) -> None:
        client = SOAK.ServerClient(["http://a", "http://b"], "tok", "default", SOAK.SoakMetrics())
        client.call_url = lambda base, *_args, **_kwargs: (0, {}) if base == "http://a" else (200, {})
        unanswered: list[int] = []
        self.assertEqual(client.call("POST", "/complete", unanswered=lambda: unanswered.append(1)), (200, {}))
        self.assertEqual(unanswered, [1])

    def test_a_registration_on_its_way_counts_as_a_rotation(self) -> None:
        client = SOAK.ServerClient("http://127.0.0.1:18081", "tok", "default", SOAK.SoakMetrics())
        runner = SOAK.SoakRunner(
            client=client, queue="q", shapes=("fanout",), duration_seconds=1.0, drain_seconds=1.0, concurrency=1,
            worker_churn_seconds=0.0, duplicate_rate=0.0, restart_container=None, restart_interval=10.0, seed=1,
        )
        during: list[bool] = []

        def register(*_args: object, **_kwargs: object) -> tuple[int, dict[str, str]]:
            # The Server has applied the registration, and its answer is on the way.
            if runner.worker_tokens:
                during.append(runner._token_rotated("w-0", "first", runner._worker_epoch("w-0")))
            return 200, {"registration_token": "second" if runner.worker_tokens else "first"}

        client.call = register
        runner._register_worker("w-0")
        self.assertFalse(runner._token_rotated("w-0", "first", runner._worker_epoch("w-0")))
        runner._register_worker("w-0")
        self.assertEqual(during, [True])
        self.assertFalse(runner._token_rotated("w-0", "second", runner._worker_epoch("w-0")))

    def test_record_run_trace_formats_history_and_attempts(self) -> None:
        metrics = SOAK.SoakMetrics()
        client = SOAK.ServerClient("http://127.0.0.1:18081", "tok", "default", metrics)
        runner = SOAK.SoakRunner(
            client=client,
            queue="q",
            shapes=("fanout",),
            duration_seconds=1.0,
            drain_seconds=1.0,
            concurrency=1,
            worker_churn_seconds=0.0,
            duplicate_rate=0.0,
            restart_container=None,
            restart_interval=10.0,
            seed=1,
        )
        runner.record_trace = True
        runner._record_run_trace(
            "wf-1",
            "run-1",
            [
                {"sequence": 1, "event_type": "WorkflowStarted", "payload": {}},
                {"sequence": 2, "event_type": "ActivityCompleted", "payload": {"activity_attempt_id": "att-1"}},
                {"sequence": 3, "event_type": "WorkflowCompleted", "payload": {}},
            ],
            allow_abandoned_post_cancel=False,
        )
        self.assertEqual(
            runner._trace_lines,
            [
                "run\twf-1/run-1\t0",
                "event\t1\tWorkflowStarted",
                "event\t2\tActivityCompleted\tatt-1",
                "event\t3\tWorkflowCompleted",
            ],
        )

    def test_trace_recorder_emits_history_receipts_and_leases_and_passes_lean_checker(self) -> None:
        rec = SOAK.SoakTraceRecorder()
        rec.record_run_history(
            "wf-soak-1",
            "run-1",
            [
                {"sequence": 1, "event_type": "WorkflowStarted", "payload": {}},
                {"sequence": 2, "event_type": "ActivityCompleted", "payload": {"activity_attempt_id": "att-1"}},
                {"sequence": 3, "event_type": "WorkflowCompleted", "payload": {}},
            ],
        )
        # Keyed signal & update: accept -> retained duplicate -> conflict -> close.
        rec.record_receipt("wf-soak-1", "signal", "k-sig", "go", 1, 202, {"command_id": "cmd-1"})
        rec.record_receipt("wf-soak-1", "signal", "k-sig", "go", 1, 202, {"command_id": "cmd-1"})
        rec.record_receipt("wf-soak-1", "signal", "k-sig", "go", 2, 409, {"reason": "request_id_conflict"})
        rec.record_receipt("wf-soak-1", "update", "k-upd", "bump", 1, 202, {"update_id": "upd-1"})
        rec.record_receipt("wf-soak-1", "update", "k-upd", "bump", 1, 202, {"update_id": "upd-1"})
        rec.record_receipt("wf-soak-1", "update", "k-upd", "bump", 101, 409, {"reason": "request_id_conflict"})
        rec.record_receipt_close("wf-soak-1")

        # Activity lease: poll -> heartbeat -> fail_retry -> retry poll -> complete -> duplicate refused.
        rec.record_lease_poll("activity", "act:a1", "w-0", 1, abandon=False)
        rec.record_lease_action("activity", "act:a1", "heartbeat", "w-0", 1, 200, {"heartbeat_recorded": True})
        rec.record_lease_action("activity", "act:a1", "fail_retry", "w-0", 1, 200, {"recorded": True})
        rec.record_lease_poll("activity", "act:a1", "w-1", 2, abandon=False)
        rec.record_lease_action("activity", "act:a1", "heartbeat", "w-1", 2, 200, {"heartbeat_recorded": True})
        rec.record_lease_action("activity", "act:a1", "complete", "w-1", 2, 200, {"recorded": True})
        rec.record_lease_action(
            "activity", "act:a1", "complete", "w-1", 2, 200, {"recorded": False, "reason": "already_completed"}
        )

        # Activity with abandon=True surviving cooperative cancel, plus stale-token rotation refusal.
        rec.record_lease_poll("activity", "act:a2", "w-0", 1, abandon=True)
        rec.record_lease_close("act:a2", "cooperatively_cancelled")
        rec.record_lease_action("activity", "act:a2", "complete", "w-0", 1, 200, {"recorded": True})

        # Server #2033: an activity attempt outlives its worker's registration. Its result
        # counts while the lease runs, and is refused once the lease has ended.
        rec.record_lease_poll("activity", "act:a3", "w-0", 1, abandon=False)
        rec.record_lease_action(
            "activity", "act:a3", "complete", "w-0", 1, 200, {"recorded": True}, token_rotated=True
        )
        rec.record_lease_poll("activity", "act:a4", "w-0", 1, abandon=False)
        rec.record_lease_action(
            "activity", "act:a4", "complete", "w-0", 1, 409, {"reason": "stale_attempt"}, token_rotated=True
        )
        rec.record_lease_poll("activity", "act:a4", "w-1", 2, abandon=False)
        rec.record_lease_action("activity", "act:a4", "complete", "w-1", 2, 200, {"recorded": True})
        rec.record_lease_poll("workflow", "wf:t1", "w-0", 1, abandon=False)
        rec.record_lease_action(
            "workflow",
            "wf:t1",
            "complete",
            "w-0",
            1,
            409,
            {"reason": "stale_attempt"},
            token_rotated=True,
        )
        rec.record_lease_poll("workflow", "wf:t1", "w-1", 2, abandon=False)
        rec.record_lease_action("workflow", "wf:t1", "complete", "w-1", 2, 200, {"recorded": True})

        # A replica recorded the completion and was killed before it answered.
        rec.record_lease_poll("workflow", "wf:t2", "w-0", 1, abandon=False)
        rec.record_unanswered("wf:t2", "complete", "w-0", 1)
        rec.record_lease_action(
            "workflow", "wf:t2", "complete", "w-0", 1, 200, {"recorded": False, "reason": "already_completed"}
        )
        # A late request of the worker before doesn't release the task of the one that has it now.
        rec.record_lease_poll("workflow", "wf:t3", "w-0", 1, abandon=False)
        rec.record_lease_poll("workflow", "wf:t3", "w-1", 2, abandon=False)
        rec.record_lease_action(
            "workflow", "wf:t3", "complete", "w-0", 1, 409, {"reason": "lease_owner_mismatch"}, token_rotated=True
        )
        rec.record_unanswered("wf:t3", "complete", "w-1", 2)
        rec.record_lease_action(
            "workflow", "wf:t3", "complete", "w-1", 2, 200, {"recorded": False, "reason": "already_completed"}
        )
        # The same for a failure, whose next attempt starts before the repeat is refused.
        rec.record_lease_poll("activity", "act:a5", "w-0", 1, abandon=False)
        rec.record_unanswered("act:a5", "fail_retry", "w-0", 1)
        rec.record_lease_poll("activity", "act:a5", "w-1", 2, abandon=False)
        rec.record_lease_action("activity", "act:a5", "fail_retry", "w-0", 1, 409, {"reason": "stale_attempt"})
        rec.record_lease_action("activity", "act:a5", "complete", "w-1", 2, 200, {"recorded": True})

        rendered = "\n".join(rec.render_lines()) + "\n"
        self.assertIn(
            "lease_op\tpoll\t0\t0\tdelivered\n# the answer to this one was lost\nlease_op\tcomplete\t0\t1\t1\taccepted\n"
            "# refused: already_completed\nlease_op\tcomplete\t0\t1\t1\trefused\n",
            rendered,
        )
        self.assertIn("receipt_run\twf-soak-1", rendered)
        self.assertIn("receipt_op\tsignal\tk-sig\tgo\t-\taccepted\t1", rendered)
        self.assertIn("receipt_op\tsignal\tk-sig\tgo\t-\tretained\t1", rendered)
        self.assertIn("receipt_op\tsignal\tk-sig\tgo\t-\tconflict\t2", rendered)
        self.assertIn("receipt_close", rendered)
        self.assertIn("lease_run\tactivity\t0", rendered)
        self.assertIn("lease_run\tactivity\t1", rendered)
        self.assertIn("lease_run\tworkflow\t0", rendered)

        # Verify against the compiled Lean trace_check executable when `lake` is available.
        lake_bin = shutil.which("lake")
        if lake_bin:
            formal_dir = ROOT / "formal"
            proc = subprocess.run(
                [lake_bin, "exe", "trace_check", "--require-all-models", "-"],
                cwd=formal_dir,
                input=rendered,
                text=True,
                capture_output=True,
                timeout=60,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, f"trace_check failed: {proc.stdout}\n{proc.stderr}")
            self.assertIn("trace_check ok:", proc.stdout)

            # A Server bug that accepts a conflicting receipt must be caught by trace_check.
            bad_rec = SOAK.SoakTraceRecorder()
            bad_rec.record_receipt("wf-bad", "signal", "k-dup", "go", 1, 202, {"command_id": "cmd-1"})
            bad_rec.record_receipt("wf-bad", "signal", "k-dup", "go", 2, 202, {"command_id": "cmd-2"})
            bad_trace = "\n".join(bad_rec.render_lines()) + "\n"
            bad_proc = subprocess.run(
                [lake_bin, "exe", "trace_check", "-"],
                cwd=formal_dir,
                input=bad_trace,
                text=True,
                capture_output=True,
                timeout=60,
                check=False,
            )
            self.assertNotEqual(bad_proc.returncode, 0, "trace_check must reject illegally accepted receipt conflict")

            # A Server bug that double-completes a leased task must be caught by trace_check.
            bad_lease = SOAK.SoakTraceRecorder()
            bad_lease.record_lease_poll("activity", "act:dup", "w-0", 1, abandon=False)
            bad_lease.record_lease_action("activity", "act:dup", "complete", "w-0", 1, 200, {"recorded": True})
            bad_lease.record_lease_action("activity", "act:dup", "complete", "w-0", 1, 200, {"recorded": True})
            bad_lease_proc = subprocess.run(
                [lake_bin, "exe", "trace_check", "-"],
                cwd=formal_dir,
                input="\n".join(bad_lease.render_lines()) + "\n",
                text=True,
                capture_output=True,
                timeout=60,
                check=False,
            )
            self.assertNotEqual(
                bad_lease_proc.returncode, 0, "trace_check must reject double-accepted task completion"
            )


class TraceOrderTests(unittest.TestCase):
    """The order of a task's requests in the trace, when their answers arrive in another one."""

    def setUp(self) -> None:
        self.rec = SOAK.SoakTraceRecorder()
        self.addCleanup(vars(SOAK.LAST_REQUEST).clear)

    def at(self, began: float, ended: float) -> object:
        SOAK.LAST_REQUEST.began, SOAK.LAST_REQUEST.ended = began, ended
        return self.rec

    def assert_trace(self, expected: list[str], fits: bool) -> None:
        lines = self.rec.render_lines()
        self.assertEqual([line.replace("\t", " ").removeprefix("lease_op ") for line in lines[2:]], expected)
        lake = shutil.which("lake")
        if lake:
            proc = subprocess.run(
                [lake, "exe", "trace_check", "-"],
                cwd=ROOT / "formal",
                input="\n".join(lines) + "\n",
                text=True,
                capture_output=True,
                timeout=60,
                check=False,
            )
            self.assertEqual(proc.returncode == 0, fits, f"{proc.stdout}\n{proc.stderr}")

    def completion_that_closes_the_run(self, began: float) -> None:
        """Worker 1 completes attempt 2, and the refusal of worker 0's attempt 1 arrives at 5.0."""
        self.at(0.0, 0.1).record_lease_poll("workflow", "wf:t", "w-0", 1)
        self.at(1.0, 1.1).record_lease_poll("workflow", "wf:t", "w-1", 2)
        self.at(4.0, 5.0).record_lease_action("workflow", "wf:t", "complete", "w-0", 1, 409, {"reason": "run_closed"})
        self.at(began, 6.0).record_lease_action("workflow", "wf:t", "complete", "w-1", 2, 200, {"recorded": True})

    def test_a_completion_comes_before_the_refusals_of_the_run_it_closed(self) -> None:
        self.completion_that_closes_the_run(began=4.9)
        self.assert_trace(
            ["register 0 registered", "poll 0 0 delivered", "register 1 registered", "advance 61", "expire accepted",
             "poll 1 0 delivered", "complete 1 2 2 accepted", "close cancelled accepted", "# refused: run_closed",
             "complete 0 1 1 refused"],
            fits=True,
        )

    def test_a_completion_that_began_after_the_run_was_closed_stays_a_fault(self) -> None:
        self.completion_that_closes_the_run(began=5.1)
        self.assert_trace(
            ["register 0 registered", "poll 0 0 delivered", "register 1 registered", "advance 61", "expire accepted",
             "poll 1 0 delivered", "close cancelled accepted", "# refused: run_closed", "complete 0 1 1 refused",
             "complete 1 2 2 accepted"],
            fits=False,
        )

    def failure_that_leads_to_attempt_2(self, began: float) -> None:
        """Worker 0 fails attempt 1, and worker 1's poll returns attempt 2 at 5.0."""
        self.at(0.0, 0.1).record_lease_poll("activity", "act:a", "w-0", 1)
        self.at(4.0, 5.0).record_lease_poll("activity", "act:a", "w-1", 2)
        self.at(5.1, 5.2).record_lease_action("activity", "act:a", "heartbeat", "w-1", 2, 200, {})
        self.at(began, 6.0).record_lease_action("activity", "act:a", "fail_retry", "w-0", 1, 200, {"recorded": True})

    def test_a_failure_comes_before_the_poll_of_its_retry(self) -> None:
        self.failure_that_leads_to_attempt_2(began=4.9)
        self.assert_trace(
            ["register 0 registered", "poll 0 0 delivered", "fail_retry 0 1 1 accepted", "register 1 registered",
             "poll 1 0 delivered", "heartbeat 1 2 2 accepted"],
            fits=True,
        )

    def test_a_failure_that_began_after_the_next_attempt_stays_a_fault(self) -> None:
        self.failure_that_leads_to_attempt_2(began=5.05)
        self.assert_trace(
            ["register 0 registered", "poll 0 0 delivered", "register 1 registered", "advance 61", "expire accepted",
             "poll 1 0 delivered", "heartbeat 1 2 2 accepted", "fail_retry 0 1 1 accepted"],
            fits=False,
        )


class VultrSoakControllerTests(unittest.TestCase):
    def _run_controller(self, extra_env: dict[str, str], mode: str = "soak") -> subprocess.CompletedProcess[str]:
        with tempfile.TemporaryDirectory() as tmp:
            env = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "GITHUB_RUN_ID": "999",
                "GITHUB_RUN_ATTEMPT": "1",
                "GITHUB_SHA": "a" * 40,
                "DW_SOAK_DRY_RUN": "1",
                "DW_SOAK_ARTIFACT_DIR": tmp,
                **extra_env,
            }
            return subprocess.run(
                ["bash", str(CONTROLLER), mode],
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )

    def test_slow_answers_fail_the_run(self) -> None:
        metrics = SOAK.SoakMetrics()
        poll, complete = "/api/worker/workflow-tasks/poll", "/api/worker/activity-tasks/t/complete"
        for seconds in (0.1, 0.2, 9.0):
            metrics.record_answer(complete, {"recorded": True}, seconds)
            metrics.record_answer(poll, {"task": None}, 5.0)
        self.assertEqual(metrics.slow_answers(), [], "a few slow ones and empty polls don't count")
        for seconds in (0.1, 1.2, 1.3):
            metrics.record_answer(poll, {"task": {"task_id": "t"}}, seconds)
        self.assertEqual(metrics.slow_answers(), ["half of the polls took 1.20 s or longer, and 1.00 s is the limit"])

    def test_locked_images_and_markdown_summary(self) -> None:
        locked = REMOTE.load_locked_images()
        self.assertIn("postgres", locked)
        self.assertIn("mysql", locked)
        self.assertIn("@sha256:", locked["postgres"])
        self.assertIn("@sha256:", locked["mysql"])
        md = REMOTE.format_markdown_summary(
            [
                {
                    "backend": "pgsql",
                    "replicas": 2,
                    "passed": True,
                    "workflows_started": 50,
                    "workflows_completed": 50,
                    "audited_runs": 72,
                    "answer_seconds": {"poll": {"p50": 0.1, "p99": 0.42}, "completion": {"p50": 0.12, "p99": 0.5}},
                    "peak_server_memory_mb": {"a": 48.2, "b": 44.1},
                    "chaos": {"server_restarts": 4, "worker_rotations": 20, "duplicate_probes": 60, "conflict_probes": 12},
                    "violation_count": 0,
                    "violations": [],
                }
            ],
            {"server_target": "abc", "plan": "vhp-4c-8gb-amd", "region": "ewr", "duration_seconds": 180, "drain_seconds": 90, "concurrency": 4},
        )
        self.assertIn("| pgsql | 2 | PASS | 50 / 50 | 72 | 0.10 / 0.42 | 0.12 / 0.50 |", md)
        self.assertIn("48.2", md)

    def test_dry_run_succeeds_and_verifies_cleanup(self) -> None:
        proc = self._run_controller({"DW_SOAK_BACKENDS": "pgsql,mysql", "DW_SOAK_MAX_SPEND_USD": "0.25"})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("Cost plan for dw-soak-chaos-999-1", proc.stdout)
        self.assertIn("DRY-RUN Vultr API: POST /instances", proc.stderr)
        self.assertIn("DRY-RUN Vultr API: DELETE /instances/dry-run-soak-vm", proc.stderr)

    def test_refuses_spend_cap_exceeded(self) -> None:
        proc = self._run_controller({"DW_SOAK_PLAN": "vhp-4c-8gb-amd", "DW_SOAK_MAX_VM_MINUTES": "90", "DW_SOAK_MAX_SPEND_USD": "0.10"})
        self.assertEqual(proc.returncode, 2)
        self.assertIn("exceeds DW_SOAK_MAX_SPEND_USD", proc.stderr)

    def test_refuses_unpinned_server_image_and_bad_backends(self) -> None:
        proc_img = self._run_controller({"DW_SOAK_SERVER_IMAGE": "durableworkflow/server:latest"})
        self.assertEqual(proc_img.returncode, 2)
        self.assertIn("digest-pinned", proc_img.stderr)

        proc_be = self._run_controller({"DW_SOAK_BACKENDS": "pgsql,pgsql"})
        self.assertEqual(proc_be.returncode, 2)
        self.assertIn("duplicate entries", proc_be.stderr)

    def test_cleanup_mode_dry_run_succeeds(self) -> None:
        proc = self._run_controller({"DW_SOAK_CLEANUP_RUN": "999-1"}, mode="cleanup")
        self.assertEqual(proc.returncode, 0, proc.stderr)


if __name__ == "__main__":
    unittest.main()
