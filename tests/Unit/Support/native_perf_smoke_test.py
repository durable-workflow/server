"""Result gates of scripts/perf/native_perf_smoke.py (Server #1727)."""

import importlib.util
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "scripts/perf"))
spec = importlib.util.spec_from_file_location("native_perf_smoke", ROOT / "scripts/perf/native_perf_smoke.py")
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)

LIMITS = {"min_completion_ratio": 0.98, "max_health_latency_seconds": 3.0, "max_server_memory_mb": 128}
MIB = 1024 * 1024


def summary(**overrides):
    base = {
        "workflows": {"requested": 1000, "start_errors": 0, "completed": 1000},
        "health": {"samples": 60, "failures": 0, "max_seconds": 0.01},
        "memory": {"samples": 60, "max_bytes": 20 * MIB, "final_bytes": 10 * MIB},
    }
    for section, values in overrides.items():
        base[section] = {**base[section], **values}
    return base


class NativePerfSmokeTest(unittest.TestCase):
    def test_a_bounded_run_passes(self):
        self.assertEqual([], smoke.evaluate(summary(), LIMITS))
        self.assertEqual([], smoke.evaluate(summary(workflows={"completed": 980}), LIMITS))

    def test_each_bound_fails_the_run(self):
        cases = {
            "start errors": summary(workflows={"start_errors": 1}),
            "completion": summary(workflows={"completed": 979}),
            "nothing requested": summary(workflows={"requested": 0, "completed": 0}),
            "no health samples": summary(health={"samples": 0, "max_seconds": None}),
            "failed health probe": summary(health={"failures": 1}),
            "slow health": summary(health={"max_seconds": 3.5}),
            "no memory samples": summary(memory={"samples": 0, "max_bytes": 0}),
            "memory peak": summary(memory={"max_bytes": 129 * MIB}),
            "no final memory": summary(memory={"final_bytes": None}),
            "memory after drain": summary(memory={"max_bytes": 20 * MIB, "final_bytes": 129 * MIB}),
        }
        for label, case in cases.items():
            with self.subTest(label):
                self.assertTrue(smoke.evaluate(case, LIMITS))

    def test_docker_memory_units(self):
        self.assertEqual(int(41.5 * MIB), smoke.parse_memory("41.5MiB / 7.7GiB"))
        self.assertEqual(2 * 1024**3, smoke.parse_memory("2GiB / 8GiB"))
        self.assertEqual(512 * 1024, smoke.parse_memory("512KiB / 1GiB"))
        for text in ("", "--", "12 parsecs / 1GiB"):
            with self.subTest(text):
                self.assertIsNone(smoke.parse_memory(text))

    def test_an_unreadable_container_has_no_sample(self):
        failed = type("Result", (), {"returncode": 1, "stdout": ""})()
        with patch.object(smoke.subprocess, "run", return_value=failed):
            self.assertIsNone(smoke.container_memory("gone"))
        with patch.object(smoke.subprocess, "run", side_effect=OSError("no docker")):
            self.assertIsNone(smoke.container_memory("gone"))

    def test_only_a_container_reference_reaches_docker(self):
        for value in ("0123456789ab", "native-perf-1-server-1"):
            with self.subTest(value):
                self.assertEqual(value, smoke.container_reference(value))
        for value in ("", "--format", "-x", "a b", "a;b", "x" * 200):
            with self.subTest(value):
                with self.assertRaises(smoke.argparse.ArgumentTypeError):
                    smoke.container_reference(value)
                with patch.object(smoke.subprocess, "run") as run:
                    self.assertIsNone(smoke.container_memory(value))
                    run.assert_not_called()

    def test_the_output_stays_inside_the_working_directory(self):
        base = Path.cwd().resolve()
        self.assertEqual(base / "build" / "perf", smoke.output_directory("build/perf"))
        self.assertEqual(base / "build", smoke.output_directory(str(base / "build")))
        for value in ("..", "../elsewhere", "/tmp", "build/../../x"):
            with self.subTest(value):
                with self.assertRaises(smoke.argparse.ArgumentTypeError):
                    smoke.output_directory(value)


if __name__ == "__main__":
    unittest.main()
