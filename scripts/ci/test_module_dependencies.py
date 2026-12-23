import pathlib
import subprocess
import sys
import tempfile
import unittest

SCRIPT = pathlib.Path(__file__).with_name("module_dependencies.py")

# store and tasks use each other; values is used by both.
MODULES = {
    "values.rs": "pub fn value() {}\n",
    "store.rs": "use super::{\n    tasks::{self, Task},\n    values,\n};\nfn read() { Self::claim(); }\n",
    "tasks.rs": "fn claim() { super::values::value(); super::store::open(); }\n",
    "http.rs": "// super::store would be a comment\nfn route() {}\n",
}


class ModuleDependencies(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.git("init", "-q")
        self.base = self.commit(MODULES)

    def git(self, *arguments):
        return subprocess.run(
            ["git", "-c", "user.name=test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false", *arguments],
            cwd=self.directory.name, capture_output=True, text=True, check=True).stdout.strip()

    def commit(self, files):
        for name, text in files.items():
            path = pathlib.Path(self.directory.name, "src/runtime", name)
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "change")
        return self.git("rev-parse", "HEAD")

    def check(self, files):
        self.git("checkout", "-q", self.base)
        head = self.commit(files)
        return subprocess.run([sys.executable, str(SCRIPT), self.base, head], cwd=self.directory.name, capture_output=True, text=True)

    def test_a_dependency_that_closes_a_cycle_fails(self):
        result = self.check({"values.rs": "fn value() { super::store::open(); }\n"})
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("inside cycles: 2 before, 5 now", result.stdout)
        self.assertIn("New: values -> store", result.stdout)

    def test_a_call_of_another_modules_store_method_counts(self):
        result = self.check({"http.rs": "fn route() { Self::claim(); }\n", "tasks.rs": MODULES["tasks.rs"] + "fn more() { Self::route(); }\n"})
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("New: http -> tasks", result.stdout)

    def test_other_dependencies_pass(self):
        for files in (
            {"http.rs": "fn route() { super::store::open(); super::tasks::open(); }\n"},
            {"values.rs": MODULES["values.rs"] + "#[cfg(test)]\nmod tests {\n    use super::super::store;\n}\n"},
            {"values.rs": "/// See super::store.\npub fn value() {}\n"},
            {"value_tests.rs": "use super::store;\n"},
        ):
            with self.subTest(files):
                result = self.check(files)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("inside cycles: 2 before, 2 now", result.stdout)

    def test_a_removed_cycle_is_reported(self):
        result = self.check({"tasks.rs": "fn claim() { super::values::value(); }\n"})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inside cycles: 2 before, 0 now", result.stdout)
        self.assertIn("Gone: store -> tasks", result.stdout)


if __name__ == "__main__":
    unittest.main()
