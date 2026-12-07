import ast
from io import BytesIO
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


RUNNER = Path(__file__).resolve().parents[3] / "scripts/conformance/replay-published-artifacts.sh"
MERGE = RUNNER.read_text().split('cat > "$run_root/merge-replay-shards.py" <<\'PY\'\n', 1)[1].split("\nPY\n", 1)[0]
DISCOVERY = RUNNER.read_text().split('<<\'PY\' > "$result_dir/server-cluster-info.log" 2>&1\n', 1)[1].split("\nPY\n", 1)[0]
REQUIRED = next(
    ast.literal_eval(node.value) for node in ast.parse(MERGE).body
    if isinstance(node, ast.Assign) and any(isinstance(target, ast.Name) and target.id == "REQUIRED"
                                          for target in node.targets)
)
GO = "go_retained_history_replay"
ARTIFACTS = ("server", "cli", "sdk-php", "sdk-python", "sdk-rust", "workflow-php", "waterline", "sdk-go")


class GoReplayAggregateTest(unittest.TestCase):
    def aggregate(self, go_report, go_exit=0):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def write(name, data):
                (root / name).write_text(json.dumps(data))

            write("pins.json", {
                "artifact_versions": {artifact: "1.2.3" for artifact in ARTIFACTS},
                "artifact_sources": {artifact: "published" for artifact in ARTIFACTS},
            })
            write("published-artifact-install.json", {
                "local_product_source_checkouts_used": False,
                "artifacts": [{"artifact": artifact, "status": "pass"} for artifact in ARTIFACTS],
            })
            for runtime in ("php", "python", "rust"):
                write(f"{runtime}-replay-shard.json", {
                    "outcome": "pass", "scenario_results": {
                        scenario: {"status": "pass"} for scenario in REQUIRED if scenario != GO
                    },
                })
            if go_report is not None:
                write("go-replay-shard.json", go_report)
            script = root / "merge-replay-shards.py"
            script.write_text(MERGE)
            run = subprocess.run(
                [sys.executable, str(script), str(root), "2026-12-07T00:00:00Z", "0", "0", "0", str(go_exit), "0"],
                capture_output=True, text=True, timeout=10, check=False,
            )
            self.assertEqual("", run.stderr)
            return run.returncode, json.loads((root / "replay-conformance-result.json").read_text())

    def test_go_result_is_required_even_if_other_runtimes_pass(self):
        complete = {"outcome": "pass", "scenario_results": {GO: {"status": "pass"}}}
        for report, exit_code, expected in (
            (None, 0, "runner_blocked"),
            ({"outcome": "pass", "scenario_results": {}}, 0, "not_covered"),
            (complete, 1, "runner_blocked"),
            ({"outcome": "fail", "scenario_results": {GO: {"status": "fail"}}}, 0, "fail"),
            (complete, 0, "pass"),
        ):
            with self.subTest(report=report, exit_code=exit_code):
                status, result = self.aggregate(report, exit_code)
                self.assertEqual(expected, result["scenario_results"][GO]["status"])
                self.assertIn("sdk-go", result["runtime_matrix"]["runtimes"])
                self.assertEqual(0 if expected == "pass" else 1, status)


class ReplayDiscoveryTest(unittest.TestCase):
    def observe(self, payload, native):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "cluster.json"
            argv = ["-", "http://127.0.0.1:8080", "fixture-token", str(output), "3.42.0", str(native)]
            with patch.object(sys, "argv", argv), patch("urllib.request.urlopen", return_value=BytesIO(json.dumps(payload).encode())):
                exec(compile(DISCOVERY, str(RUNNER), "exec"), {})
            return json.loads(output.read_text())

    def test_published_native_does_not_need_the_php_replay_manifest(self):
        payload = {"implementation": "rust", "version": "3.42.0", "development": False,
                   "capabilities": dict.fromkeys(("history_export", "workflow_tasks", "activity_tasks"), True)}
        self.assertEqual(payload, self.observe(payload, 1))
        for override in ({"version": "3.41.0"}, {"development": True}, {"implementation": "php"}, {"capabilities": {}}):
            with self.subTest(override=override), self.assertRaisesRegex(SystemExit, "pinned Native replay runtime"):
                self.observe({**payload, **override}, 1)

    def test_legacy_php_replay_still_requires_its_contract(self):
        payload = {"replay_verification_contract": {"schema_version": 1}}
        self.assertEqual(payload, self.observe(payload, 0))
        with self.assertRaisesRegex(SystemExit, "replay_verification_contract"):
            self.observe({}, 0)


if __name__ == "__main__":
    unittest.main()
