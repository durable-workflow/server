#!/usr/bin/env python3
"""Exercise the always-step's owned-directory refusal before deleting fixtures."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


class DatabaseTlsCleanupTest(unittest.TestCase):
    def test_owned_partial_and_repeated_cleanup(self):
        with tempfile.TemporaryDirectory() as runner:
            owned = Path(runner) / "dw-server-tls-123-1-feature"
            owned.mkdir()
            (owned / "fixture").write_text("fixture")
            for _ in range(2):
                result = self.cleanup(runner, str(owned))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertFalse(owned.exists())

    def test_foreign_and_parent_traversal_are_refused(self):
        with tempfile.TemporaryDirectory() as runner:
            foreign = Path(runner) / "foreign"
            foreign.mkdir()
            (foreign / "protected").write_text("keep")
            prefix = Path(runner) / "dw-server-tls-123"
            prefix.mkdir()
            for target in [str(foreign), str(prefix / ".." / "foreign"), runner, "/"]:
                result = self.cleanup(runner, target)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual((foreign / "protected").read_text(), "keep")

    @staticmethod
    def cleanup(runner, target):
        return subprocess.run(
            ["bash", str(Path(__file__).with_name("cleanup-database-tls.sh"))],
            env={**os.environ, "RUNNER_TEMP": runner, "TLS_TEST_ROOT": target},
            capture_output=True,
            text=True,
            check=False,
        )


class DatabaseTlsRunnerInputsTest(unittest.TestCase):
    """The native runner's image mode refuses bad inputs before any resource."""

    RUNNER = Path(__file__).resolve().parents[1] / "conformance" / "native-database-tls.sh"

    def run_fixture(self, *, image=None, project="tls-123-2-verify", arguments=None):
        with tempfile.TemporaryDirectory() as runner:
            root = Path(runner)
            binaries = root / "bin"
            binaries.mkdir()
            marker = root / "docker-called"
            docker = binaries / "docker"
            docker.write_text(
                '#!/bin/sh\nprintf called > "$DOCKER_MARKER"\n'
                'case " $* " in *" up "*) exit 88 ;; esac\n'
            )
            docker.chmod(0o755)
            resources = root / "resources"
            if arguments is None:
                arguments = ["--image", image or "example/server@sha256:" + "a" * 64]
            result = subprocess.run(
                ["bash", str(self.RUNNER), *arguments],
                env={
                    **os.environ,
                    "PATH": f"{binaries}:{os.environ['PATH']}",
                    "DOCKER_MARKER": str(marker),
                    "TLS_TEST_PROJECT": project,
                    "TLS_TEST_ROOT": str(resources),
                    "GITHUB_ACTIONS": "true",
                    "GITHUB_RUN_ID": "123",
                    "GITHUB_RUN_ATTEMPT": "2",
                    "GITHUB_JOB": "verify",
                },
                capture_output=True,
                text=True,
                check=False,
            )
            return result, marker.exists(), resources.exists()

    def test_mutable_or_missing_image_is_refused_before_resources(self):
        for arguments in (
            ["--image", "example/server:latest"],
            ["--image", "example/server@sha256:" + "a" * 63],
            ["--image"],
            ["--image", "example/server@sha256:" + "a" * 64, "extra"],
            [],
            ["--unknown"],
        ):
            with self.subTest(arguments=arguments):
                result, docker_called, resources_created = self.run_fixture(arguments=arguments)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertFalse(docker_called)
                self.assertFalse(resources_created)

    def test_another_ci_job_scope_is_refused_before_resources(self):
        result, docker_called, resources_created = self.run_fixture(project="tls-123-2-another-job")
        self.assertEqual(result.returncode, 2)
        self.assertFalse(docker_called)
        self.assertFalse(resources_created)

    def test_original_ci_scope_reaches_the_fixture_launcher(self):
        result, docker_called, _ = self.run_fixture()
        self.assertEqual(result.returncode, 88, result.stderr)
        self.assertTrue(docker_called)


if __name__ == "__main__":
    unittest.main()
