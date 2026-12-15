import datetime as dt
import importlib.util
import pathlib
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[3]
spec = importlib.util.spec_from_file_location(
    "dockerhub_maintenance", ROOT / "scripts/ci/dockerhub_maintenance.py"
)
hub = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hub)

NOW = dt.datetime(2026, 12, 15, tzinfo=dt.timezone.utc)


def tag(name, days_ago):
    return {"name": name, "last_updated": (NOW - dt.timedelta(days=days_ago)).isoformat()}


class RetentionPlanTest(unittest.TestCase):
    def plan(self, tags, **kw):
        delete, kept = hub.plan(tags, NOW, **kw)
        return set(delete), set(kept)

    def test_aliases_and_latest_are_never_deleted(self):
        delete, _ = self.plan([tag("latest", 400), tag("3", 400), tag("3.1", 400), tag("0", 400), tag("0.2", 400)])
        self.assertEqual(delete, set())

    def test_retired_php_server_tags_are_kept(self):
        tags = [tag(f"2.{m}.{p}", 300) for m in range(3) for p in range(5)] + [tag("2.1.0-rc.1", 300)]
        delete, _ = self.plan(tags)
        self.assertEqual(delete, set())

    def test_old_native_patches_keep_newest_of_each_minor(self):
        tags = [tag("3.1.0", 90), tag("3.1.1", 89), tag("3.1.2", 88), tag("3.2.0", 80)]
        delete, kept = self.plan(tags, keep_newest=0)
        self.assertEqual(delete, {"3.1.0", "3.1.1"})
        self.assertLessEqual({"3.1.2", "3.2.0"}, kept)

    def test_recent_native_patches_are_kept(self):
        tags = [tag("3.5.0", 3), tag("3.5.1", 2), tag("3.5.2", 1)]
        delete, _ = self.plan(tags, keep_newest=0)
        self.assertEqual(delete, set())

    def test_newest_native_patches_are_kept_even_when_old(self):
        tags = [tag(f"3.9.{p}", 200 - p) for p in range(5)]
        delete, _ = self.plan(tags, keep_newest=3)
        self.assertEqual(delete, {"3.9.0", "3.9.1"})

    def test_zero_x_keeps_only_newest_patch_of_each_minor(self):
        tags = [tag(f"0.2.{p}", 1) for p in (74, 75, 701)]
        delete, kept = self.plan(tags)
        self.assertEqual(delete, {"0.2.74", "0.2.75"})
        self.assertIn("0.2.701", kept)

    def test_prerelease_deleted_only_after_final_exists(self):
        tags = [tag("3.0.0-rc.1", 100), tag("3.0.0", 90), tag("3.1.0-rc.1", 100), tag("3.2.0-rc.1", 1), tag("3.2.0", 1)]
        delete, kept = self.plan(tags)
        self.assertEqual(delete, {"3.0.0-rc.1"})
        self.assertLessEqual({"3.1.0-rc.1", "3.2.0-rc.1"}, kept)

    def test_explicit_keep_wins(self):
        tags = [tag("0.2.2", 300), tag("0.2.701", 200)]
        delete, _ = self.plan(tags, keep=["0.2.2"])
        self.assertEqual(delete, set())


if __name__ == "__main__":
    unittest.main()
