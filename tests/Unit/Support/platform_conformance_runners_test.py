"""Platform-conformance manifests name runners that exist.

Server #1727 retired the PHP-stack host runners. A manifest keeps a retired
script under `retired_runner` and names the current native runner in
`runner_path` and `native_runners`. Every Server path it names outside
`retired_runner` must exist in this repository.
"""

import json
import pathlib
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[3]
MANIFESTS = sorted((ROOT / "static/platform-conformance").glob("*.json")) + [
    ROOT / "src/runtime/principal-attribution-contract.v2.json",
]
SERVER = {None, "server", "durable-workflow/server"}
PATH_KEYS = ("runner_path", "runner_command", "host_runner_path", "scenario_runner_path",
             "server_lifecycle_path", "php_worker_fixture", "php_client_fixture", "path", "command")


def runner_paths(node, repository=None, where="$"):
    """Yield (location, repository, path) for every runner path outside retired_runner."""
    if isinstance(node, list):
        for index, item in enumerate(node):
            yield from runner_paths(item, repository, f"{where}[{index}]")
        return
    if not isinstance(node, dict):
        return
    repository = node.get("repository", node.get("runner_repository", repository))
    for key, value in node.items():
        if key == "retired_runner":
            continue
        if key in PATH_KEYS and isinstance(value, str) and ("/" in value):
            yield f"{where}.{key}", repository, value.split(" ")[0]
        else:
            yield from runner_paths(value, repository, f"{where}.{key}")


class PlatformConformanceRunnersTest(unittest.TestCase):
    def test_server_runner_paths_exist(self):
        checked = 0
        for manifest in MANIFESTS:
            contract = json.loads(manifest.read_text()).get("host_runner_contract")
            for where, repository, path in runner_paths(contract, where="host_runner_contract"):
                if repository not in SERVER:
                    continue
                checked += 1
                with self.subTest(manifest=manifest.name, location=where):
                    self.assertTrue((ROOT / path).is_file(), f"{manifest.name} {where} names missing {path}")
        self.assertGreater(checked, 0)

    def test_retired_runners_name_their_retirement(self):
        for manifest in MANIFESTS:
            text = manifest.read_text()
            for retired in _retired(json.loads(text)):
                with self.subTest(manifest=manifest.name):
                    self.assertEqual(retired.get("retired_by"), "durable-workflow/server#1727")
                    self.assertEqual(retired.get("repository"), "durable-workflow/server")

    def test_native_runners_lead_with_the_primary_runner(self):
        for manifest in MANIFESTS:
            contract = json.loads(manifest.read_text()).get("host_runner_contract") or {}
            native = contract.get("native_runners")
            if not native:
                continue
            with self.subTest(manifest=manifest.name):
                self.assertEqual(
                    (contract.get("runner_repository"), contract.get("runner_path"), contract.get("runner_command")),
                    (native[0]["repository"], native[0]["path"], native[0]["command"]),
                )


def _retired(node):
    if isinstance(node, list):
        for item in node:
            yield from _retired(item)
    elif isinstance(node, dict):
        for key, value in node.items():
            if key == "retired_runner":
                yield value
            else:
                yield from _retired(value)


if __name__ == "__main__":
    unittest.main()
