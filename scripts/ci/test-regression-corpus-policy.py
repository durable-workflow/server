#!/usr/bin/env python3
"""Adversarial checks for regression-corpus policy enforcement."""

from __future__ import annotations

import fnmatch
import json
import runpy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

VALIDATOR = Path(__file__).with_name("validate-regression-corpus.py")
REPOSITORY_ROOT = VALIDATOR.parents[2]
REPOSITORY_POLICY = REPOSITORY_ROOT / "regression-corpus-policy.json"
RUST_PATH_LEVEL_CODEC_BOUNDARIES = {
    "src/codec.rs",
    "src/codec/avro_json.rs",
    "src/codec/ordered.rs",
    "src/codec/protected.rs",
    "src/codec/validation.rs",
    "src/codec/wire_order.rs",
    "src/runtime/command_payloads.rs",
    "src/runtime/input_envelope.rs",
    "src/runtime/start_request.rs",
}
RUST_CONTENT_GUARDED_BOUNDARIES = {
    "src/runtime/execution.rs",
    "src/runtime/external_resolution.rs",
    "src/runtime/store.rs",
    "src/runtime/workflow_streams.rs",
}
VERIFY_NATIVE_ASSERTION = runpy.run_path(
    str(VALIDATOR.with_name("replay-native-codec-counterfactual.py"))
)["verify_assertion_result"]


def run(*arguments: str, cwd: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        list(arguments),
        cwd=cwd,
        check=False,
        capture_output=True,
        text=True,
    )


class NativeProofReceiptTest(unittest.TestCase):
    def test_every_snapshot_requires_the_exact_public_assertion_outcome(self) -> None:
        receipt = f"durable-workflow-native-codec-assertion/v1:portable-fixture:{'ab' * 32}:workflow_input_envelope"
        passed = "test result: ok. 1 passed; 0 failed; 0 ignored;"
        failed = "test result: FAILED. 0 passed; 1 failed; 0 ignored;"
        for expectation, code, report in ((True, 0, passed), (False, 101, failed)):
            expected = "pass" if expectation else "fail"
            with self.subTest(expected=expected):
                result = subprocess.CompletedProcess([], code, f"{receipt}:{expected}\n{report}\n")
                self.assertEqual(expected, VERIFY_NATIVE_ASSERTION(result, "snapshot", receipt, expectation))

        later_failure = subprocess.CompletedProcess([], 101, f"{receipt}:pass\n{failed}\n")
        different_assertion = receipt.replace("workflow_input_envelope", "workflow_input_refusal")
        wrong_receipt = subprocess.CompletedProcess([], 101, f"{different_assertion}:fail\n{failed}\n")
        duplicate = subprocess.CompletedProcess([], 101, f"{receipt}:fail\n{receipt}:fail\n{failed}\n")
        for result in (later_failure, wrong_receipt, duplicate):
            with self.subTest(output=result.stdout), self.assertRaisesRegex(ValueError, "unexpected proof result"):
                VERIFY_NATIVE_ASSERTION(result, "defective-base", receipt, False)


class RepositoryPolicyContractTest(unittest.TestCase):
    def test_repository_policy_declares_rust_binding_and_only_active_rust_guards(self) -> None:
        policy = json.loads(REPOSITORY_POLICY.read_text(encoding="utf-8"))
        self.assertEqual("server", policy["repository"])
        self.assertEqual("rust", policy["binding"])
        guards = policy["categories"]["codec"]["guards"]
        globs = [guard["glob"] for guard in guards]

        retired = [glob for glob in globs if glob.startswith(("app/", "rust/"))]
        self.assertEqual([], retired, f"retired guards remain in policy: {retired}")

        path_guards = [guard["glob"] for guard in guards if "content_patterns" not in guard]
        missing_path_guards = sorted(
            path
            for path in RUST_PATH_LEVEL_CODEC_BOUNDARIES
            if not any(fnmatch.fnmatchcase(path, guard) for guard in path_guards)
        )
        self.assertEqual([], missing_path_guards)

        content_guards = {guard["glob"] for guard in guards if "content_patterns" in guard}
        self.assertEqual(RUST_CONTENT_GUARDED_BOUNDARIES, content_guards)

        for glob in globs:
            matched = [
                candidate
                for candidate in REPOSITORY_ROOT.rglob("*.rs")
                if fnmatch.fnmatchcase(candidate.relative_to(REPOSITORY_ROOT).as_posix(), glob)
            ]
            self.assertTrue(matched, f"policy guard matches no Rust files: {glob}")


class RegressionCorpusPolicyTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name)
        (self.root / "src/codec").mkdir(parents=True)
        (self.root / "src/runtime").mkdir(parents=True)
        (self.root / "tests/Fixtures/CodecRegression").mkdir(parents=True)
        (self.root / "tests/Fixtures/NativeCodecRegressionProofs").mkdir(parents=True)
        (self.root / "src/codec.rs").write_text("pub fn decode() -> i64 { 0 }\n")
        (self.root / "src/codec/wire_order.rs").write_text("pub fn encode_ordered_value() -> i64 { 1 }\n")
        (self.root / "src/runtime/store.rs").write_text(
            'pub fn input_envelope() -> &\'static str { "baseline" }\n'
            'pub fn unrelated() -> i64 { 1 }\n'
        )
        self.write_json(
            "tests/Fixtures/CodecRegression/base.json",
            self.codec_fixture("base-codec-case", "0", "AA==", bindings=["php", "rust"]),
        )
        self.write_policy()
        self.git("init", "--quiet")
        self.git("config", "--local", "user.name", "Regression Corpus Test")
        self.git("config", "--local", "user.email", "regression-corpus@example.invalid")
        self.git("add", "--all")
        self.git("commit", "--quiet", "--message=baseline")
        self.base_ref = self.git("rev-parse", "HEAD").stdout.strip()

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def git(self, *arguments: str) -> subprocess.CompletedProcess[str]:
        result = run("git", *arguments, cwd=self.root)
        if result.returncode != 0:
            self.fail(f"git command failed: {arguments!r}\n{result.stdout}\n{result.stderr}")
        return result

    def write_json(self, relative_path: str, value: dict[str, Any]) -> None:
        target = self.root / relative_path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(json.dumps(value, indent=2) + "\n")

    def write_policy(
        self,
        *,
        binding: str = "rust",
        extra_guards: list[dict[str, Any]] | None = None,
    ) -> None:
        guards: list[dict[str, Any]] = [
            {"glob": "src/codec.rs"},
            {"glob": "src/codec/*.rs"},
            {
                "glob": "src/runtime/store.rs",
                "content_patterns": [
                    r"(?i)\b(?:codec|payload|envelope|input_envelope|output_envelope)\b",
                ],
            },
        ]
        if extra_guards:
            guards.extend(extra_guards)
        self.write_json(
            "regression-corpus-policy.json",
            {
                "$schema": "https://example.invalid/policy-schema.json",
                "schema": "durable-workflow.regression-corpus-policy/v1",
                "repository": "server",
                "binding": binding,
                "categories": {
                    "codec": {
                        "fixtures": [
                            {
                                "glob": "tests/Fixtures/CodecRegression/*.json",
                                "format": "codec-regression-v1",
                            }
                        ],
                        "guards": guards,
                    }
                },
            },
        )

    @staticmethod
    def codec_fixture(
        identity: str,
        value: str,
        wire: str,
        *,
        bindings: list[str] | None = None,
    ) -> dict[str, Any]:
        return {
            "$schema": "https://example.invalid/evidence-schema.json",
            "fixture_schema": "durable-workflow.codec-regression/v1",
            "id": identity,
            "protocol": {
                "codec": "avro",
                "schema": "example.Value",
                "version": "1",
                "fingerprint": None,
            },
            "bindings": ["rust"] if bindings is None else bindings,
            "value": {"type": "long", "value": value},
            "framing": {"encoding": "base64", "wire_base64": wire},
            "failure_policy": {"operation": "round_trip", "error": None},
        }

    def validate(self, *extra_args: str) -> subprocess.CompletedProcess[str]:
        return run(
            sys.executable,
            str(VALIDATOR),
            "--root",
            str(self.root),
            "--base-ref",
            self.base_ref,
            *extra_args,
            cwd=self.root,
        )

    def add_native_wire_change(
        self,
        *,
        boundary: str = "src/runtime/store.rs",
        rust_binding: bool = True,
        proof_boundaries: list[str] | None = None,
    ) -> tuple[str, str]:
        if boundary == "src/runtime/store.rs":
            (self.root / boundary).write_text(
                'pub fn input_envelope() -> &\'static str { "verified" }\n'
                'pub fn unrelated() -> i64 { 1 }\n'
            )
        else:
            (self.root / boundary).write_text("pub fn decode() -> i64 { 1 }\n")
        fixture = "tests/Fixtures/CodecRegression/native-wire.json"
        bindings = ["php", "rust"] if rust_binding else ["php"]
        self.write_json(fixture, self.codec_fixture("native-wire", "19", "Ew==", bindings=bindings))
        proof = "tests/Fixtures/NativeCodecRegressionProofs/native-wire.json"
        self.write_json(
            proof,
            {
                "$schema": "https://example.invalid/native-server-codec-counterfactual-schema.json",
                "proof_schema": "durable-workflow.native-server-codec-counterfactual/v1",
                "fixture": fixture,
                "boundaries": [boundary] if proof_boundaries is None else proof_boundaries,
            },
        )
        return fixture, proof

    def test_unrelated_rust_change_passes_without_review_or_proof(self) -> None:
        (self.root / "src/runtime/store.rs").write_text(
            'pub fn input_envelope() -> &\'static str { "baseline" }\n'
            'pub fn unrelated() -> i64 { 2 }\n'
        )
        result = self.validate()
        self.assertEqual(0, result.returncode, result.stderr)
        report = json.loads(result.stdout)
        self.assertFalse(report["counts"]["codec"]["related_change"])
        self.assertEqual([], report["review_required_paths"])

    def test_guarded_rust_change_without_fixture_reports_review_required(self) -> None:
        (self.root / "src/codec.rs").write_text("pub fn decode() -> i64 { 42 }\n")
        result = self.validate()
        self.assertEqual(0, result.returncode, result.stderr)
        report = json.loads(result.stdout)
        self.assertTrue(report["counts"]["codec"]["related_change"])
        self.assertEqual(0, report["counts"]["codec"]["native_counterfactual_proofs"])
        self.assertEqual(["src/codec.rs"], report["review_required_paths"])

    def test_guarded_rust_change_with_native_proof_passes(self) -> None:
        self.add_native_wire_change()
        result = self.validate()
        self.assertEqual(0, result.returncode, result.stderr)
        report = json.loads(result.stdout)
        self.assertEqual(1, report["counts"]["codec"]["native_counterfactual_proofs"])
        self.assertEqual(1, report["counts"]["codec"]["counterfactual_proofs"])
        self.assertEqual([], report["review_required_paths"])

    def test_native_proof_requires_rust_binding_on_new_fixture(self) -> None:
        self.add_native_wire_change(rust_binding=False)
        result = self.validate()
        self.assertNotEqual(0, result.returncode)
        self.assertIn("rust", result.stderr)

    def test_native_proof_rejects_test_module_boundary(self) -> None:
        self.add_native_wire_change(proof_boundaries=["src/runtime/codec_regression_tests.rs"])
        result = self.validate()
        self.assertNotEqual(0, result.returncode)
        self.assertIn("production Rust source", result.stderr)

    def test_native_proof_rejects_orphan_proof_without_guarded_change(self) -> None:
        proof = "tests/Fixtures/NativeCodecRegressionProofs/orphan.json"
        self.write_json(
            proof,
            {
                "$schema": "https://example.invalid/native-server-codec-counterfactual-schema.json",
                "proof_schema": "durable-workflow.native-server-codec-counterfactual/v1",
                "fixture": "tests/Fixtures/CodecRegression/base.json",
                "boundaries": ["src/codec.rs"],
            },
        )
        result = self.validate()
        self.assertNotEqual(0, result.returncode)
        self.assertIn("needs a new fixture and guarded change", result.stderr)

    def test_new_php_proof_manifest_is_rejected(self) -> None:
        (self.root / "src/codec.rs").write_text("pub fn decode() -> i64 { 2 }\n")
        self.write_json(
            "tests/Fixtures/CodecRegression/native-wire.json",
            self.codec_fixture("native-wire", "19", "Ew=="),
        )
        self.write_json(
            "tests/Fixtures/CodecRegressionProofs/native-wire.json",
            {
                "$schema": "https://example.invalid/server-codec-counterfactual-schema.json",
                "proof_schema": "durable-workflow.server-codec-counterfactual/v1",
                "fixture": "tests/Fixtures/CodecRegression/native-wire.json",
                "test": "tests/Feature/ExampleTest.php",
                "boundaries": ["src/codec.rs"],
            },
        )
        result = self.validate()
        self.assertNotEqual(0, result.returncode)
        self.assertIn("NativeCodecRegressionProofs", result.stderr)

    def test_existing_fixture_cannot_be_mutated_or_deleted(self) -> None:
        self.write_json(
            "tests/Fixtures/CodecRegression/base.json",
            self.codec_fixture("base-codec-case", "1", "Ag=="),
        )
        mutated = self.validate()
        self.assertNotEqual(0, mutated.returncode)
        self.assertIn("immutable fixture file", mutated.stderr)

        (self.root / "tests/Fixtures/CodecRegression/base.json").unlink()
        deleted = self.validate()
        self.assertNotEqual(0, deleted.returncode)
        self.assertIn("immutable fixture file", deleted.stderr)

    def test_active_guard_cannot_be_removed_but_dead_guard_can_be_pruned(self) -> None:
        self.write_policy(extra_guards=[{"glob": "app/Http/Controllers/Api/*.php"}])
        self.git("add", "regression-corpus-policy.json")
        self.git("commit", "--quiet", "--message=add-dead-guard")
        self.base_ref = self.git("rev-parse", "HEAD").stdout.strip()

        # Pruning a guard matching zero files in base and current succeeds.
        self.write_policy()
        pruned = self.validate()
        self.assertEqual(0, pruned.returncode, pruned.stderr)

        # Removing an active guard matching src/codec.rs fails.
        policy = json.loads((self.root / "regression-corpus-policy.json").read_text())
        policy["categories"]["codec"]["guards"] = [
            g for g in policy["categories"]["codec"]["guards"] if g["glob"] != "src/codec.rs"
        ]
        self.write_json("regression-corpus-policy.json", policy)
        weakened = self.validate()
        self.assertNotEqual(0, weakened.returncode)
        self.assertIn("cannot remove or change a base selector", weakened.stderr)

    def test_binding_cannot_change_away_from_rust(self) -> None:
        self.write_policy(binding="php")
        result = self.validate()
        self.assertNotEqual(0, result.returncode)
        self.assertIn("binding cannot change", result.stderr)

    def test_retired_php_archive_forbids_reintroducing_app_or_mutating_record(self) -> None:
        for executor in (
            "tests/Support/ServerCodecRegressionBoundary.php",
            "tests/Support/ServerCodecRegressionBoundaryV2.php",
            "tests/Support/ServerCodecRegressionFixture.php",
            "tests/Support/ServerCodecRegressionFixtureExecutor.php",
            "tests/Support/ServerCodecRegressionFixtureExecutorV2.php",
            "tests/Support/ServerCodecRegressionFixtureExecutorV3.php",
            "tests/Support/ServerCodecRegressionLegacyRegistry.php",
        ):
            target = self.root / executor
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text("<?php\n")
        self.git("add", "tests/Support")
        self.git("commit", "--quiet", "--message=seed-php-archive")
        archive_commit = self.git("rev-parse", "HEAD").stdout.strip()

        for path in (self.root / "tests/Support").glob("*.php"):
            path.unlink()
        self.write_json(
            "resources/release/retired-php-source.json",
            {
                "schema": "durable-workflow.server.retired-php-source/v1",
                "revision": archive_commit,
            },
        )
        self.write_json(
            "tests/Fixtures/CodecRegression/legacy-php-only.json",
            self.codec_fixture("legacy-php-only", "2", "BA==", bindings=["php"]),
        )
        self.write_policy(binding="php", extra_guards=[{"glob": "app/**/*.php"}])
        self.git("add", "--all")
        self.git("commit", "--quiet", "--message=retire-php")
        self.base_ref = self.git("rev-parse", "HEAD").stdout.strip()

        # One-way migration from php -> rust + pruning dead app/** guard succeeds
        # while preserving the historical php-only fixture.
        self.write_policy(binding="rust")
        migrated = self.validate()
        self.assertEqual(0, migrated.returncode, migrated.stderr)

        # Reintroducing app/ is refused.
        (self.root / "app").mkdir()
        (self.root / "app/Old.php").write_text("<?php\n")
        reintroduced = self.validate()
        self.assertNotEqual(0, reintroduced.returncode)
        self.assertIn("belong in the archive", reintroduced.stderr)
        (self.root / "app/Old.php").unlink()
        (self.root / "app").rmdir()

        # Mutating retired-php-source.json is refused.
        self.write_json(
            "resources/release/retired-php-source.json",
            {
                "schema": "durable-workflow.server.retired-php-source/v1",
                "revision": "0" * 40,
            },
        )
        tampered = self.validate()
        self.assertNotEqual(0, tampered.returncode)
        self.assertIn("immutable", tampered.stderr)


if __name__ == "__main__":
    unittest.main()
