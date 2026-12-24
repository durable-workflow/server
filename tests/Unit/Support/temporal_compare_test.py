#!/usr/bin/env python3
"""Temporal comparison race (Server #1081): pins, durability, headline and controller guards.

Runs with plain python3 or `uv run --project scripts/perf python -m unittest`.
The controller tests run the script in dry-run mode, which makes no Vultr call.
"""

from __future__ import annotations

from argparse import Namespace
import base64
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import re
import tempfile
from textwrap import dedent
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "scripts" / "perf"))

import temporal_compare as tc  # noqa: E402

CONTROLLER = ROOT / "scripts/perf/run-vultr-temporal-compare.sh"
WORKFLOW = ROOT / ".github/workflows/temporal-compare.yml"


def rep(seconds: float, ok: bool = True) -> dict:
    return {"ok": ok, "race_seconds": seconds if ok else None, "workflow_seconds": {"p50": seconds / 2, "p95": seconds * 0.9}}


def slot(race: str, index: int, system: str, seconds: list[float], ok: bool = True) -> dict:
    record = {"race": race, "slot": index, "system": system, "reps": [rep(value, ok) for value in seconds], "warmup": None}
    record["summary"] = tc.system_summary(record["reps"])
    return record


class PinsTest(unittest.TestCase):
    def test_every_locked_image_is_a_digest(self):
        images = tc.load_images_lock()
        for name in ("temporal", "roadrunner", "php", "mysql", "postgres", "node-ui", "rust-builder", "uv"):
            self.assertIn(name, images)
            self.assertRegex(images[name]["ref"], r"@sha256:[0-9a-f]{64}$")

    def test_harness_dockerfiles_use_only_locked_digests(self):
        images = tc.load_images_lock()
        for dockerfile in tc.HARNESS_DOCKERFILES:
            self.assertEqual([], tc.dockerfile_pin_errors(ROOT / dockerfile, images), dockerfile)

    def test_unpinned_or_unlisted_base_is_refused(self):
        images = tc.load_images_lock()
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Dockerfile"
            path.write_text(
                "FROM temporalio/temporal:latest AS a\n"
                "FROM php@sha256:" + "0" * 64 + "\n"
                "FROM a\n"
            )
            errors = tc.dockerfile_pin_errors(path, images)
        self.assertEqual(2, len(errors), errors)
        self.assertIn("not pinned by digest", errors[0])
        self.assertIn("not in images.lock.json", errors[1])

    def test_compose_service_must_run_a_locked_or_built_image(self):
        images = tc.load_images_lock()
        config = {"services": {
            "temporal": {"image": images["temporal"]["ref"]},
            "native-sqlite": {"image": "dw-race/native:abc"},
            "mysql": {"image": "mysql:8.0"},
        }}
        errors = tc.compose_image_errors(config, images, {"dw-race/native:abc"})
        self.assertEqual(["service mysql image mysql:8.0 is neither locked nor built by the harness"], errors)

    def test_worker_lock_files_pin_both_sdks(self):
        sdk = tc.composer_versions(tc.HARNESS / "workers/sdk-php/composer.lock")
        temporal = tc.composer_versions(tc.HARNESS / "workers/roadrunner/composer.lock")
        self.assertIn("durable-workflow/sdk", sdk)
        self.assertIn("temporal/sdk", temporal)
        experimental = tc.composer_versions(tc.HARNESS / "workers/sdk-php-v2/composer.lock")
        self.assertEqual("3.70.0", experimental["durable-workflow/sdk"])
        self.assertEqual("3.70.0", sdk["durable-workflow/sdk"])
        self.assertIsNotNone(tc.uv_lock_version(ROOT / "scripts/perf/uv.lock", "temporalio"))

    def test_instance_worker_preflight_accepts_only_the_qualified_selected_lock(self):
        paired = tc.php_worker_directory(paired=True) / tc.COMPOSER_LOCK
        shared = tc.php_worker_directory(paired=False)
        entrypoint = shared / "worker.php"
        self.assertEqual("3.70.0", tc.verify_instance_worker(paired, entrypoint))
        # A lock with any other SDK release is refused.
        older = json.loads(paired.read_text())
        for package in older["packages"]:
            if package["name"] == "durable-workflow/sdk":
                package["version"] = "3.38.0"
        with tempfile.TemporaryDirectory() as directory:
            altered = Path(directory) / tc.COMPOSER_LOCK
            altered.write_text(json.dumps(older))
            with self.assertRaisesRegex(ValueError, "qualified for v2 and local activities"):
                tc.verify_instance_worker(altered, entrypoint)
        lock = json.loads(paired.read_text())
        for package in lock["packages"]:
            if package["name"] == "durable-workflow/sdk":
                package["dist"]["reference"] = "0" * 40
        with tempfile.TemporaryDirectory() as directory:
            altered = Path(directory) / tc.COMPOSER_LOCK
            altered.write_text(json.dumps(lock))
            with self.assertRaisesRegex(ValueError, "qualified for v2 and local activities"):
                tc.verify_instance_worker(altered, entrypoint)
            altered = Path(directory) / "worker.php"
            altered.write_text("<?php\n")
            with self.assertRaisesRegex(ValueError, "qualified for v2 and local activities"):
                tc.verify_instance_worker(paired, altered)


class DurabilityTest(unittest.TestCase):
    def volume(self, target: str) -> dict:
        return {"type": "volume", "source": "data", "target": target}

    def mysql_config(self, **overrides) -> dict:
        config = {"services": {
            "mysql": {"command": ["--innodb-flush-log-at-trx-commit=1", "--sync-binlog=1", "--require-secure-transport=ON"],
                      "volumes": [self.volume("/var/lib/mysql")]},
            "native-mysql": {"environment": {"DB_SSLMODE": "require"}},
        }}
        for service, values in overrides.items():
            config["services"][service].update(values)
        return config

    def test_default_durability_passes(self):
        self.assertEqual([], tc.durability_errors(self.mysql_config(), "native-mysql"))

    def test_relaxed_commit_flush_is_refused(self):
        config = self.mysql_config(mysql={"command": ["--innodb-flush-log-at-trx-commit=2", "--require-secure-transport=ON"]})
        errors = tc.durability_errors(config, "native-mysql")
        self.assertTrue(any("non-default durability" in error for error in errors), errors)

    def test_plaintext_mysql_is_refused(self):
        config = self.mysql_config(**{"native-mysql": {"environment": {"DB_SSLMODE": "prefer"}}})
        self.assertIn("native-mysql must connect with DB_SSLMODE=require", tc.durability_errors(config, "native-mysql"))
        config = self.mysql_config(mysql={"command": ["--sync-binlog=1"], "volumes": [self.volume("/var/lib/mysql")]})
        self.assertTrue(any("require-secure-transport" in error for error in tc.durability_errors(config, "native-mysql")))

    def test_sqlite_pragmas_memory_and_tmpfs_are_refused(self):
        for service in (
            {"command": ["server", "start-dev", "--sqlite-pragma", "synchronous=OFF"], "volumes": [self.volume("/home/temporal")]},
            {"command": ["server", "start-dev"], "volumes": [self.volume("/home/temporal")], "environment": {"X": "mode=memory"}},
            {"command": ["server", "start-dev"], "tmpfs": ["/home/temporal"], "volumes": [self.volume("/home/temporal")]},
            {"command": ["server", "start-dev"]},
        ):
            self.assertNotEqual([], tc.durability_errors({"services": {"temporal": service}}, "temporal"), service)

    def test_postgres_settings_are_refused_when_relaxed(self):
        for value in ("fsync=off", "synchronous_commit=off", "full_page_writes=off"):
            config = {"services": {"postgres": {"command": ["postgres", "-c", value], "volumes": [self.volume("/var/lib/postgresql/data")]}}}
            self.assertNotEqual([], tc.durability_errors(config, "native-pgsql"), value)

    def test_runtime_answers(self):
        self.assertEqual([], tc.mysql_durability_errors("1\t1\t1"))
        self.assertEqual(["MySQL innodb_flush_log_at_trx_commit is 2, expected 1"], tc.mysql_durability_errors("2\t1\t1"))
        self.assertEqual([], tc.postgres_durability_errors("on|on|on"))
        self.assertEqual(["PostgreSQL synchronous_commit is off, expected on"], tc.postgres_durability_errors("on|off|on"))

    def test_busy_host_is_refused(self):
        self.assertEqual([], tc.busy_host_errors({"role": "target", "cpu_busy_fraction": 0.02, "running_containers": 0}, 0.1))
        errors = tc.busy_host_errors({"role": "target", "cpu_busy_fraction": 0.4, "running_containers": 2}, 0.1)
        self.assertEqual(2, len(errors))
        self.assertTrue(tc.busy_host_errors({"role": "driver", "cpu_busy_fraction": None}, 0.1))


class IdlePreflightTest(unittest.TestCase):
    def setUp(self):
        self.probes = [(tc.DockerHost(role, None), "locked-image", f"race-idle-{role}")
                       for role in ("target", "driver")]
        self.config = Namespace(idle_seconds=5, idle_wait_seconds=20, idle_cpu_threshold=0.1,
                                allow_busy_hosts=False, guest_process_diagnostics=False)
        self.provenance = {"hosts": {"target": {}, "driver": {}}, "preflight": []}

    def test_both_hosts_must_pass_the_same_attempt(self):
        loads = {"target": iter([0.2, 0.01, 0.03]), "driver": iter([0.03, 0.4, 0.02])}

        def measure(host, *_):
            return {"role": host.role, "cpu_busy_fraction": next(loads[host.role]), "cpu_model": "fixture CPU"}

        with patch.object(tc, "preflight", side_effect=measure), patch.object(tc.time, "monotonic", side_effect=[0, 0, 5, 10]):
            tc.wait_for_idle_hosts(self.probes, self.config, "batch-0-native", self.provenance)

        attempts = self.provenance["preflight"]
        self.assertEqual([1, 1, 2, 2, 3, 3], [sample["attempt"] for sample in attempts])
        self.assertEqual(["target", "driver"] * 3, [sample["role"] for sample in attempts])
        self.assertTrue(all(sample["slot"] == "batch-0-native" for sample in attempts))
        self.assertEqual({"cpu_model": "fixture CPU"}, self.provenance["hosts"]["target"])

    def test_expired_wait_refuses_a_busy_or_unmeasurable_pair(self):
        def measure(host, *_):
            if host.role == "driver":
                raise subprocess.TimeoutExpired(["docker", "run"], 5)
            return {"role": host.role, "cpu_busy_fraction": 0.3}

        with patch.object(tc, "preflight", side_effect=measure), patch.object(tc.time, "monotonic", side_effect=[0, 0, 18]):
            with self.assertRaisesRegex(RuntimeError, "did not become idle in 20s.*driver host idle sample timed out"):
                tc.wait_for_idle_hosts(self.probes, self.config, "batch-0-native", self.provenance)
        self.assertEqual("idle sample timed out", self.provenance["preflight"][1]["error"])

    def test_last_timeout_retains_the_latest_measured_host_refusal(self):
        samples = {"target": iter((0.51, None)), "driver": iter((0.02, 0.03))}

        def measure(host, *unused):
            fraction = next(samples[host.role])
            if fraction is None:
                raise subprocess.TimeoutExpired("docker", 1)
            return {"role": host.role, "cpu_busy_fraction": fraction}

        with patch.object(tc, "preflight", side_effect=measure), patch.object(tc.time, "monotonic", side_effect=[0, 0, 5, 18]):
            with self.assertRaisesRegex(RuntimeError, "target host idle sample timed out.*target host is busy: 51.0% CPU"):
                tc.wait_for_idle_hosts(self.probes, self.config, "batch-0-native", self.provenance)

    def test_a_previous_slots_container_still_counts_as_busy(self):
        host = Mock(role="target")
        host.run.side_effect = [
            Mock(stdout="cpu 10 0 10 80 0 0 0 0\ncpu 11 0 10 89 0 0 0 0\n0.00 0.00\nmodel name: test\n"),
            Mock(stdout="race-idle-driver\nrace-previous-server\n"),
        ]
        with patch.object(tc.time, "monotonic", return_value=0):
            check = tc.preflight(host, "locked-image", "race-idle-target", 5, 20, {"race-idle-target", "race-idle-driver"})
        self.assertEqual(0.1, check["cpu_busy_fraction"])
        self.assertEqual({"user": 0.1, "kernel": 0.0, "iowait": 0.0}, check["cpu_activity_fraction"])
        self.assertEqual(1, check["running_containers"])
        self.assertIn("target host runs 1 other containers", tc.busy_host_errors(check, 0.1))
        self.assertIn("never", host.run.call_args_list[0].args)
        self.assertNotIn("--pid", host.run.call_args_list[0].args)

    def test_guest_sample_attributes_active_ticks_and_refuses_pid_reuse(self):
        def stat(pid, name, start, user, system):
            fields = ["S"] + ["0"] * 19
            fields[11] = str(user)
            fields[12] = str(system)
            fields[19] = str(start)
            return f"{pid} ({name}) {' '.join(fields)}\n"

        before = (
            stat(11, "db) flush", 500, 5, 12)
            + stat(12, "db) flush", 600, 1, 2)
            + stat(13, "old", 700, 1, 0)
            + stat(14, "departed", 800, 50, 30)
        )
        after = (
            stat(11, "db) flush", 500, 23, 22)
            + stat(12, "db) flush", 600, 15, 10)
            + stat(13, "new", 900, 40, 20)
            + "15 (partial process record\n"
        )
        host = Mock(role="target")
        host.run.side_effect = [
            Mock(stdout=before + "DW_HOST_CPU\ncpu 0 0 0 100 0 0 0 0\ncpu 60 0 0 140 0 0 0 0\n"
                        "0.00 0.00\nmodel name: test\nDW_PROCESS_AFTER\n" + after),
            Mock(stdout=""),
        ]
        with patch.object(tc.time, "monotonic", return_value=0):
            check = tc.preflight(host, "locked-image", "race-idle-target", 5, 20, set(), True)
        self.assertEqual(0.6, check["cpu_busy_fraction"])
        self.assertEqual([{"command": "db? flush", "cpu_ticks": 50, "host_cpu_fraction": 0.5}],
                         check["guest_process_activity"])
        arguments = host.run.call_args_list[0].args
        self.assertEqual("host", arguments[arguments.index("--pid") + 1])
        self.assertIn("--read-only", arguments)
        self.assertEqual("ALL", arguments[arguments.index("--cap-drop") + 1])

    def test_a_timed_out_sampler_gets_a_scoped_cleanup_within_the_deadline(self):
        host = Mock(role="target")
        host.run.side_effect = [subprocess.TimeoutExpired(["docker", "run"], 17), Mock()]
        with patch.object(tc.time, "monotonic", side_effect=[0, 17]):
            with self.assertRaises(subprocess.TimeoutExpired):
                tc.preflight(host, "locked-image", "race-idle-target", 5, 20, {"race-idle-target"})
        self.assertEqual(("rm", "-f", "race-idle-target"), host.run.call_args_list[1].args)
        self.assertEqual({"check": False, "timeout": 3}, host.run.call_args_list[1].kwargs)


class SqliteFileStateTest(unittest.TestCase):
    def test_reads_sizes_and_checkpoints_without_failing_the_rep(self):
        compose = Mock()
        compose.run.return_value = subprocess.CompletedProcess(
            [], 0, "database.sqlite=100941824 database.sqlite-wal=682659312 checkpoints=81", "")
        self.assertEqual({"database_bytes": 100941824, "wal_bytes": 682659312, "wal_checkpoints": 81},
                         tc.sqlite_file_state(compose))
        args = compose.run.call_args
        self.assertEqual(("exec", "-T", "native-sqlite", "bash", "-c", tc.SQLITE_FILE_STATE), args.args)
        self.assertFalse(args.kwargs["check"])
        compose.run.return_value = subprocess.CompletedProcess([], 0, "database.sqlite=4096 database.sqlite-wal=0 checkpoints=", "")
        self.assertEqual({"database_bytes": 4096, "wal_bytes": 0, "wal_checkpoints": 0}, tc.sqlite_file_state(compose))
        compose.run.return_value = subprocess.CompletedProcess([], 1, "", "no such service")
        self.assertIsNone(tc.sqlite_file_state(compose))
        compose.run.side_effect = subprocess.TimeoutExpired("docker", 30)
        self.assertIsNone(tc.sqlite_file_state(compose))


def sampler_log(start: float, seconds: int, busy: int = 100, iowait: int = 10, running: int = 3) -> str:
    """Docker-timestamped sampler lines for a 2-CPU host (200 jiffies a second)."""
    lines = []
    for index in range(seconds + 1):
        moment = tc.datetime.fromtimestamp(start + index, tc.timezone.utc)
        stamp = moment.strftime("%Y-%m-%dT%H:%M:%S") + ".123456789Z"
        idle = 200 - busy - iowait
        user, system, softirq = busy * 6 // 10, busy * 2 // 10, busy * 2 // 10
        cpu = f"cpu  {1000 + user * index} 0 {500 + system * index} {9000 + idle * index} {50 + iowait * index} 0 {10 + softirq * index} 0 0 0"
        groups = f"G {'a' * 64} {5_000_000 + 600_000 * index} G {'b' * 64} {7_000_000 + 300_000 * index} G {'c' * 64} {1_000 * index} "
        lines.append(f"{stamp} {cpu} procs_running {running} procs_blocked 1 {groups}")
    return "\n".join(lines) + "\n"


class TargetCpuTest(unittest.TestCase):
    names = {"a" * 64: "native-mysql", "b" * 64: "mysql", "c" * 64: "sampler"}

    def test_sampler_script_is_valid_and_reads_this_host(self):
        script = tc.CPU_SAMPLER.replace(str(tc.CPU_SAMPLER_MAX_SAMPLES), "1")
        self.assertNotEqual(script, tc.CPU_SAMPLER)
        subprocess.run(["sh", "-n", "-c", tc.CPU_SAMPLER], check=True)
        line = subprocess.run(["sh", "-c", script], check=True, capture_output=True, text=True, timeout=30).stdout.strip()
        samples = tc.parse_cpu_samples(f"2026-12-12T00:00:00.5Z {line}\n")
        self.assertEqual(1, len(samples), line)
        self.assertEqual(8, len(samples[0]["cpu"]))
        self.assertGreaterEqual(samples[0]["procs_running"], 1)

    def test_parses_timestamped_lines_and_skips_malformed_ones(self):
        text = sampler_log(1_000.0, 2) + "2026-12-12T00:00:00Z cpu 1 2\nnot a sample\n"
        samples = tc.parse_cpu_samples(text)
        self.assertEqual(3, len(samples))
        self.assertAlmostEqual(1_000.123456789, samples[0]["at"], places=6)
        self.assertEqual([1000, 0, 500, 9000, 50, 0, 10, 0], samples[0]["cpu"])
        self.assertEqual((3, 1), (samples[0]["procs_running"], samples[0]["procs_blocked"]))
        self.assertEqual(5_600_000, samples[1]["cgroups"]["a" * 64])

    def test_window_keeps_only_intervals_inside_the_race(self):
        samples = tc.parse_cpu_samples(sampler_log(1_000.0, 20))
        window = tc.cpu_window(samples, 1_005.0, 1_015.0, self.names)
        # Samples at 1005.12 .. 1014.12 lie inside, so nine whole intervals.
        self.assertEqual(9, len(window["intervals"]))
        seconds, user, system, idle, iowait, steal, run_queue, blocked = window["intervals"][0]
        self.assertEqual((0.3, 0.2, 0.45, 0.05, 0.0, 2, 1), (user, system, idle, iowait, steal, run_queue, blocked))
        self.assertEqual({"native-mysql": 9 * 600_000, "mysql": 9 * 300_000, "sampler": 9 * 1_000}, window["cgroup_usec"])
        self.assertIsNone(tc.cpu_window(samples, None, 1_015.0, self.names))
        self.assertIsNone(tc.cpu_window(samples, 2_000.0, 2_010.0, self.names))

    def test_summary_pools_reps_and_attributes_container_cpu(self):
        quiet = tc.cpu_window(tc.parse_cpu_samples(sampler_log(0.0, 10, busy=40)), 0.0, 11.0, self.names)
        busy = tc.cpu_window(tc.parse_cpu_samples(sampler_log(100.0, 10, busy=180, iowait=0, running=5)), 100.0, 111.0, self.names)
        summary = tc.cpu_summary([quiet, None, busy])
        self.assertEqual((20, 2), (summary["samples"], summary["reps"]))
        self.assertEqual(0.1, summary["idle"]["p50"])
        self.assertEqual(0.75, summary["idle"]["p95"])
        self.assertAlmostEqual(0.425, summary["idle"]["mean"], places=3)
        self.assertEqual(4, summary["run_queue"]["p95"])
        self.assertEqual(0.3, summary["container_cpu_fraction"]["native-mysql"])
        self.assertEqual(["native-mysql", "mysql", "sampler"], list(summary["container_cpu_fraction"]))
        self.assertIsNone(tc.cpu_summary([None]))

    def test_slot_samples_the_target_and_rewrites_reps_with_their_windows(self):
        config = {"local_stand_in": False, "workers": 1, "warmup_workflows": 0, "workflows": 20, "reps": 2,
                  "start_concurrency": 1, "native_close_observation": tc.NATIVE_CLOSE_OBSERVATION}
        args = Namespace(target_address="127.0.0.1", native_port=8080, rep_timeout=30)
        record = {"race": "five-steps", "slot": 2, "system": "native-mysql", "reps": [], "warmup": None}
        windows = iter([(1_000.0, 1_010.0), (1_020.0, 1_030.0)])
        sql = []

        def target_compose_run(command, *arguments, **options):
            if command == "exec" and arguments[1] == "mysql":
                sql.append(arguments[-1])
                if arguments[-1] == tc.MYSQL_STATUS:
                    waits = 1 if sql.count(tc.MYSQL_STATUS) == 1 else 3
                    return Namespace(stdout=json.dumps({"status": {"Innodb_row_lock_waits": str(waits), "Questions": "10"}}) + "\n")
                if arguments[-1] == tc.MYSQL_DIGESTS:
                    return Namespace(stdout=json.dumps({"digest": "SELECT `engine` FROM ...", "calls": 4, "total_seconds": 2.0,
                                                        "lock_seconds": 1.5, "rows_examined": 4}) + "\n"
                                     + json.dumps({"totals": {"calls": 4, "total_seconds": "2.0", "lock_seconds": 1.5}}) + "\n")
                if arguments[-1] == tc.MYSQL_PREPARED:
                    insert = {"statement": "INSERT INTO workflow_history_events(id) VALUES (?)", "calls": 6, "total_seconds": 0.6,
                              "cpu_seconds": 0.2, "rows_examined": 0, "rows_affected": 6}
                    return Namespace(stdout="".join(json.dumps(row) + "\n" for row in (
                        {"by": "time"} | insert, {"by": "cpu"} | insert,
                        {"prepared_totals": {"statements": 1, "calls": 6, "total_seconds": 0.6, "cpu_seconds": 0.2}},
                        {"command": "statement/com/Execute", "calls": 8, "total_seconds": 0.7, "cpu_seconds": 0.3},
                        {"trigger": "dw_child_summary_history_insert", "calls": 6, "total_seconds": 0.01, "cpu_seconds": 0.01},
                    )))
                return Namespace(stdout="1\t1\tON\n")
            return Namespace(stdout="")

        def driver_run(command, *arguments, **options):
            if command == "run":
                start, end = next(windows)
                return Namespace(stdout=json.dumps(rep(end - start) | {"first_start_sent_at": start, "last_close_observed_at": end}), stderr="")
            return Namespace(stdout="worker" if command == "ps" else "")

        def target_run(command, *arguments, **options):
            if command == "logs":
                return Namespace(stdout=sampler_log(995.0, 40))
            if command == "ps":
                return Namespace(stdout="".join(f"{key}\t{'' if value == 'sampler' else value}\t{'test-cpu-t2-five-steps' if value == 'sampler' else 'x'}\n"
                                                for key, value in self.names.items()))
            return Namespace(stdout="")

        target, target_compose, driver_compose = Mock(), Mock(), Mock()
        target.run.side_effect = target_run
        target_compose.volumes.return_value = []
        target_compose.run.side_effect = target_compose_run
        driver_compose.run.side_effect = driver_run
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.object(tc, "Compose", side_effect=[target_compose, driver_compose]),
            patch.object(tc, "compose_image_errors", return_value=[]),
            patch.object(tc, "durability_errors", return_value=[]),
            patch.object(tc, "mysql_durability_errors", return_value=[]),
            patch.object(tc, "wait_for_idle_hosts"),
            patch.object(tc.time, "sleep"),
        ):
            output = Path(directory)
            (output / "logs").mkdir()
            (output / "reps").mkdir()
            tc.run_slot(record, args, config, Mock(), target, {"temporal": {"ref": "temporal"}}, set(),
                        {"DW_RACE_LOADGEN_IMAGE": "loadgen"}, "test", output, {})
            commands = [call.args[0] for call in target.run.call_args_list]
            self.assertEqual(["run", "logs", "ps", "rm"], commands)
            started = target.run.call_args_list[0].args
            for option in ("--read-only", "--cgroupns", "--network", "--user"):
                self.assertIn(option, started)
            self.assertEqual("test-cpu-t2-five-steps", started[started.index("--name") + 1])
            first = json.loads((output / "reps" / "five-steps-2-native-mysql-rep1.json").read_text())
            self.assertEqual(9, len(first["target_cpu"]["intervals"]))
            self.assertIn(" procs_running ", (output / "cpu" / "five-steps-2-native-mysql-target.log").read_text())
        self.assertEqual([tc.MYSQL_DIGEST_RESET, tc.MYSQL_STATUS, tc.MYSQL_DIGESTS, tc.MYSQL_STATUS, tc.MYSQL_PREPARED], sql[-5:])
        statements = record["mysql_statements"]
        prepared = statements["prepared"]
        self.assertEqual(["INSERT INTO workflow_history_events(id) VALUES (?)"], [row["statement"] for row in prepared["by_total_time"]])
        self.assertEqual(6.0, prepared["by_cpu_time"][0]["rows_affected"])
        self.assertEqual(0.75, prepared["totals"]["coverage"])
        self.assertEqual("dw_child_summary_history_insert", prepared["triggers"][0]["trigger"])
        self.assertEqual({"Innodb_row_lock_waits": 2, "Questions": 0}, statements["status_delta"])
        self.assertEqual(2.0, statements["totals"]["total_seconds"])
        summary = tc.system_summary(record["reps"])
        self.assertEqual(18, summary["target_cpu"]["samples"])
        self.assertEqual(0.45, summary["target_cpu"]["idle"]["p50"])

    def test_summary_reports_cpu_per_cell_the_locking_gate_and_mysql_statements(self):
        config = {
            "races": ["five-steps"], "backends": ["mysql"], "system_order": ["temporal", "native-mysql", "temporal"],
            "workflows": 200, "reps": 2, "workers": 6, "step_milliseconds": 20, "warmup_workflows": 20,
            "native_close_observation": tc.NATIVE_CLOSE_OBSERVATION, "drift_threshold": 0.10, "local_stand_in": False, "idle_preflight_enforced": True,
            "target_plan": "vhp-2c-4gb-amd", "driver_plan": "vhp-4c-8gb-amd", "region": "ewr",
        }
        busy = tc.cpu_window(tc.parse_cpu_samples(sampler_log(0.0, 10, busy=180, iowait=4)), 0.0, 11.0, self.names)
        slots = []
        for index, system in enumerate(config["system_order"]):
            reps = [rep(10.0) | {"name": f"rep{n}", "target_cpu": busy if system == "native-mysql" else None} for n in (1, 2)]
            slots.append({"race": "five-steps", "slot": index, "system": system, "reps": reps, "warmup": None})
        slots[1]["mysql_statements"] = {
            "statements": [{"digest": "SELECT `engine` FROM `dw_server_schema` WHERE ... FOR UPDATE", "calls": 3000,
                            "total_seconds": 30.0, "lock_seconds": 25.0, "rows_examined": 3000}],
            "totals": {"calls": 90000.0, "total_seconds": 120.0, "lock_seconds": 26.0},
            "status_delta": {"Innodb_row_lock_waits": 2900, "Innodb_row_lock_time": 24000, "Innodb_os_log_fsyncs": 3000},
            "prepared": {
                "by_total_time": [{"statement": "UPDATE workflow_tasks SET status='leased' WHERE id=?", "calls": 2000.0, "total_seconds": 4.0,
                                   "cpu_seconds": 1.0, "lock_seconds": 0.0, "rows_examined": 2000.0, "rows_affected": 2000.0,
                                   "rows_sent": 0.0, "no_index_used": 0.0}],
                "by_cpu_time": [{"statement": "SELECT r.id FROM workflow_runs r WHERE r.namespace=?", "calls": 100.0, "total_seconds": 2.0,
                                 "cpu_seconds": 1.8, "lock_seconds": 0.0, "rows_examined": 50000.0, "rows_affected": 0.0,
                                 "rows_sent": 400.0, "no_index_used": 100.0}],
                "totals": {"statements": 200.0, "calls": 60000.0, "total_seconds": 40.0, "cpu_seconds": 20.0,
                           "rows_examined": 90000.0, "coverage": 1.0},
                "commands": [{"command": "statement/com/Execute", "calls": 60000.0, "total_seconds": 40.0, "cpu_seconds": 20.0}],
                "triggers": [{"trigger": "dw_child_summary_task_update", "calls": 6000.0, "total_seconds": 0.3, "cpu_seconds": 0.2}],
            },
        }
        summary = tc.build_summary(config, {"hosts": {}}, slots, [])
        markdown = tc.render_summary(summary)
        self.assertIn("changed from 3.50.0 to 3.70.0 with the run of 27 December 2026", markdown)
        self.assertIn("### Target CPU during the timed reps", markdown)
        self.assertIn("| five-steps | 1 | native-mysql | 20 | 8.0% | 8.0% | 8.0% | 2.0% | 2.0% | 54.0% |", markdown)
        self.assertIn("native-mysql 30.0%, mysql 15.0%, sampler 0.1%", markdown)
        self.assertIn("| five-steps | 0 | temporal | 0 | n/a |", markdown)
        self.assertIn("**#1683 gate:** during Native MySQL five-steps the target was 8.0% idle at the median", markdown)
        self.assertIn("which is below the 30% idle CPU", markdown)
        self.assertIn("| `SELECT 'engine' FROM 'dw_server_schema' WHERE ... FOR UPDATE` | 3000 | 30.000 | 25.0% | 10.000 | 25.000 | n/a | 3000 |", markdown)
        self.assertIn("60000 executions of 200 statements, 40.000 s total, 20.000 s CPU, 90000 rows examined; 100.0% of `statement/com/Execute`.", markdown)
        self.assertIn("| `UPDATE workflow_tasks SET status='leased' WHERE id=?` | 2000 | 4.000 | 10.0% | 2.000 | 1.000 | 0.000 | 2000 | 2000 | 0 | 0 |", markdown)
        self.assertIn("| `SELECT r.id FROM workflow_runs r WHERE r.namespace=?` | 100 | 2.000 | 5.0% | 20.000 | 1.800 | 0.000 | 50000 | 0 | 400 | 100 |", markdown)
        self.assertIn("| `dw_child_summary_task_update` | 6000 | 0.300 | 0.200 |", markdown)
        self.assertIn("90000 statements, 120.000 s total latency, 26.000 s lock time. InnoDB row lock waits: 2900 (24000 ms); redo log fsyncs 3000", markdown)
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            (output / "summary.json").write_text(json.dumps(summary))
            (output / "reps").mkdir()
            for record in slots:
                for entry in record["reps"]:
                    (output / "reps" / f"five-steps-{record['slot']}-{record['system']}-{entry['name']}.json").write_text(json.dumps(entry))
            self.assertEqual(0, tc.summarize_command(Namespace(output=directory)))
            self.assertEqual(markdown.split("\n", 1)[1], (output / "summary.md").read_text().split("\n", 1)[1])

    def test_a_missing_sampler_or_database_never_fails_the_slot(self):
        target = Mock()
        target.run.side_effect = RuntimeError("no such image")
        self.assertFalse(tc.start_cpu_sampler(target, "temporal", "x"))
        compose = Mock()
        compose.run.side_effect = RuntimeError("exec failed")
        self.assertIsNone(tc.reset_mysql_digests(compose))
        self.assertIsNone(tc.read_mysql_digests(compose, {}))
        record = {"reps": [{"name": "rep1", "first_start_sent_at": 1.0, "last_close_observed_at": 2.0}]}
        with tempfile.TemporaryDirectory() as directory:
            (Path(directory) / "reps").mkdir()
            tc.attach_target_cpu(record, "", {}, Path(directory), "label")
        self.assertIsNone(record["reps"][0]["target_cpu"])


class HeadlineTest(unittest.TestCase):
    def slots(self, temporal=(10.0, 10.2), sqlite=8.0, mysql=11.0, pgsql=9.0):
        result = [slot("five-steps", 0, "temporal", [temporal[0]] * 3)]
        index = 1
        for backend, seconds in (("sqlite", sqlite), ("mysql", mysql), ("pgsql", pgsql)):
            if seconds is not None:
                result.append(slot("five-steps", index, f"native-{backend}", [seconds, seconds + 0.2, seconds - 0.2]))
                index += 1
        result.append(slot("five-steps", index, "temporal", [temporal[1]] * 3))
        return result

    def test_system_order_brackets_native_with_temporal(self):
        self.assertEqual(["temporal", "native-sqlite", "native-mysql", "native-pgsql", "temporal"], tc.system_order(list(tc.BACKENDS)))

    def test_headline_is_the_slowest_backend(self):
        headline = tc.race_headline(self.slots(), 0.10)
        self.assertTrue(headline["usable"], headline["reasons"])
        self.assertEqual("mysql", headline["slowest_native_backend"])
        self.assertAlmostEqual(11.0 / 10.1, headline["ratio_slowest_native_to_temporal"], places=3)
        self.assertAlmostEqual(0.02, headline["temporal_drift_fraction"], places=4)

    def test_sqlite_is_never_the_headline_alone(self):
        headline = tc.race_headline(self.slots(mysql=None, pgsql=None), 0.10)
        self.assertFalse(headline["usable"])
        self.assertIsNone(headline["ratio_slowest_native_to_temporal"])
        self.assertTrue(any("needs SQLite, MySQL and PostgreSQL" in reason for reason in headline["reasons"]))

    def test_temporal_drift_marks_the_run_unusable(self):
        headline = tc.race_headline(self.slots(temporal=(10.0, 11.5)), 0.10)
        self.assertFalse(headline["usable"])
        self.assertTrue(any("drifted" in reason for reason in headline["reasons"]))

    def test_a_failed_rep_marks_the_run_unusable(self):
        slots = self.slots()
        slots[2] = slot("five-steps", 2, "native-mysql", [11.0, 11.0], ok=False)
        self.assertFalse(tc.race_headline(slots, 0.10)["usable"])

    def test_summary_and_markdown(self):
        config = {
            "races": ["five-steps"], "backends": list(tc.BACKENDS), "system_order": tc.system_order(list(tc.BACKENDS)),
            "workflows": 200, "reps": 3, "workers": 6, "step_milliseconds": 20, "warmup_workflows": 20,
            "native_close_observation": tc.NATIVE_CLOSE_OBSERVATION, "drift_threshold": 0.10, "local_stand_in": True, "idle_preflight_enforced": False,
            "target_plan": "vhp-2c-4gb-amd", "driver_plan": "vhp-4c-8gb-amd", "region": "ewr",
        }
        slots = [{key: value for key, value in record.items() if key != "summary"} for record in self.slots()]
        summary = tc.build_summary(config, {"hosts": {}}, slots, [])
        self.assertTrue(summary["usable"])
        self.assertFalse(summary["publishable"], "a local stand-in is never publishable")
        markdown = tc.render_summary(summary)
        self.assertIn("| five-steps | mysql |", markdown)
        self.assertIn("not publishable", markdown)
        json.dumps(summary)

    def test_race_result_times_from_first_start_to_last_close(self):
        workflows = [
            {"id": "a", "start_sent": 100.0, "start_acked": 100.01, "closed": 101.0, "status": "completed"},
            {"id": "b", "start_sent": 100.1, "start_acked": 100.12, "closed": 102.5, "status": "completed"},
        ]
        result = tc.race_result("native", "five-steps", workflows, [], "list")
        self.assertTrue(result["ok"])
        self.assertAlmostEqual(2.5, result["race_seconds"])
        self.assertEqual(2, result["workflow_seconds"]["count"])
        workflows[1]["status"] = "failed"
        result = tc.race_result("native", "five-steps", workflows, [], "list")
        self.assertFalse(result["ok"])
        self.assertIsNone(result["race_seconds"])


class NativeCloseObservationTest(unittest.TestCase):
    """Server #1683: native closes come from a per-workflow history long poll, never a timed list."""

    def serve(self, history_pages):
        import http.server
        import threading
        from urllib.parse import parse_qs, urlparse

        requests = []
        lock = threading.Lock()

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def answer(self, status, body):
                data = json.dumps(body).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_POST(self):
                length = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(length))
                with lock:
                    requests.append(("POST", self.path, None))
                self.answer(201, {"workflow_id": body["workflow_id"], "run_id": "run-" + body["workflow_id"]})

            def do_GET(self):
                url = urlparse(self.path)
                query = parse_qs(url.query)
                after = int(base64.b64decode(query["next_page_token"][0])) if "next_page_token" in query else None
                with lock:
                    requests.append(("GET", url.path, {"after": after, "wait": query.get("wait_new_event", [None])[0]}))
                if not url.path.endswith("/history"):
                    return self.answer(500, {"message": "only the history long poll is expected"})
                pages = history_pages.get(after, [])
                self.answer(200, {"events": pages, "next_page_token": None})

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return server, requests

    def args(self, server, workflows=2):
        return Namespace(address=f"127.0.0.1:{server.server_address[1]}", race="five-steps", workflows=workflows,
                         task_queue="q", id_prefix="t", start_concurrency=1, timeout=30)

    def test_follows_each_runs_history_to_its_terminal_event_without_listing(self):
        history = {
            0: [{"sequence": 1, "event_type": "WorkflowStarted"}, {"sequence": 2, "event_type": "WorkflowTaskScheduled"}],
            2: [{"sequence": 3, "event_type": "ActivityCompleted"}],
            3: [{"sequence": 4, "event_type": "WorkflowCompleted"}],
        }
        server, requests = self.serve(history)
        result = tc.native_race(self.args(server))
        self.assertTrue(result["ok"], result["errors"])
        self.assertEqual(2, result["completed"])
        self.assertEqual(tc.NATIVE_CLOSE_OBSERVATION, result["observation"])
        polls = [details for method, path, details in requests if method == "GET"]
        self.assertTrue(all(path.endswith("/history") for method, path, _ in requests if method == "GET"),
                        "no list, describe or other timed poll")
        self.assertEqual(6, len(polls), "one long poll per history page, per workflow")
        self.assertTrue(all(poll["wait"] == "1" for poll in polls))
        self.assertEqual([0, 0, 2, 2, 3, 3], sorted(poll["after"] for poll in polls), "the cursor follows the last sequence read")
        self.assertGreater(result["race_seconds"], 0)

    def test_an_unexpected_terminal_event_fails_the_batch(self):
        server, _ = self.serve({0: [{"sequence": 1, "event_type": "WorkflowFailed"}]})
        result = tc.native_race(self.args(server, workflows=1))
        self.assertFalse(result["ok"])
        self.assertIn("closed as failed", " ".join(result["errors"]))
        self.assertIsNone(result["race_seconds"])

    def test_summary_names_the_observation_and_keeps_older_runs_honest(self):
        self.assertIn("history long poll", tc.close_observation_sentence({"native_close_observation": tc.NATIVE_CLOSE_OBSERVATION}))
        legacy = tc.close_observation_sentence({"native_poll_interval_ms": 50})
        self.assertIn("listing running workflows every 50 ms", legacy)
        self.assertIn("native database load", legacy)


class GroupCommitSummaryTest(unittest.TestCase):
    def setUp(self):
        self.config = {"races": ["five-steps", "five-local-steps"], "reps": 3,
                       "drift_threshold": 0.1, "system_order": ["native-mysql"] * 4,
                       "group_commit_abba": True}
        self.slots = []
        for race in self.config["races"]:
            for index, variant in enumerate(tc.GROUP_COMMIT_ORDER):
                seconds = 4.0 if variant == "baseline" or race == "five-local-steps" else 3.0
                record = slot(race, index, "native-mysql", [seconds] * 3)
                record["variant"] = variant
                if variant == "batch":
                    record["commits_by_members_1_to_4"] = [5, 6, 1, 0] if race == "five-local-steps" else [2, 8, 0, 1]
                self.slots.append(record)

    def test_each_race_has_its_own_ratio(self):
        summary = tc.group_commit_summary(self.config, {}, self.slots, [])
        self.assertTrue(summary["usable"])
        self.assertFalse(summary["publishable"])
        self.assertEqual(0.75, summary["races"]["five-steps"]["batch_to_baseline"])
        self.assertEqual(1.0, summary["races"]["five-local-steps"]["batch_to_baseline"])
        self.assertIn("| five-steps | 4.000 | 3.000 | 0.750 |", tc.render_group_commit_summary(summary))

    def test_no_ratio_without_measurement_and_remote_mode_evidence(self):
        self.slots[0]["reps"] = [rep(0)] * 3
        self.slots[1]["commits_by_members_1_to_4"] = [0, 0, 0, 0]
        self.slots[2]["reps"] = [rep(4)] * 3
        summary = tc.group_commit_summary(self.config, {}, self.slots, [])
        self.assertFalse(summary["usable"])
        remote = summary["races"]["five-steps"]
        self.assertIsNone(remote["batch_to_baseline"])
        self.assertIn("both variants need two positive race medians", remote["reasons"])
        self.assertIn("batch exceeded the drift threshold", remote["reasons"])
        self.assertIn("slot 1 lacks grouped commit evidence", remote["reasons"])

    def test_warmup_groups_do_not_qualify_singleton_only_timed_repetitions(self):
        counts = tc.group_counts_delta([2, 1, 1, 0], [40, 1, 1, 0])
        self.assertEqual([38, 0, 0, 0], counts)
        self.slots[1]["commits_by_members_1_to_4"] = counts
        summary = tc.group_commit_summary(self.config, {}, self.slots, [])
        self.assertFalse(summary["usable"])
        remote = summary["races"]["five-steps"]
        self.assertIsNone(remote["batch_to_baseline"])
        self.assertIn("slot 1 lacks grouped commit evidence", remote["reasons"])
        self.assertEqual(1.0, summary["races"]["five-local-steps"]["batch_to_baseline"])

    def test_local_steps_must_group_too(self):
        # Workflow-task completions, local-activity markers included, join
        # groups, so a five-local-steps batch slot that never grouped did
        # not run the variant.
        self.slots[5]["commits_by_members_1_to_4"] = [40, 0, 0, 0]
        summary = tc.group_commit_summary(self.config, {}, self.slots, [])
        local = summary["races"]["five-local-steps"]
        self.assertIsNone(local["batch_to_baseline"])
        self.assertIn("slot 1 lacks grouped commit evidence", local["reasons"])
        self.assertEqual(0.75, summary["races"]["five-steps"]["batch_to_baseline"])

    def test_rejects_a_counter_that_decreased_during_measurement(self):
        with self.assertRaisesRegex(RuntimeError, "counts decreased"):
            tc.group_counts_delta([2, 1, 0, 0], [3, 0, 0, 0])

    def test_group_probe_uses_native_loopback_and_reads_token_on_stdin(self):
        target = Mock()
        compose = Mock()
        native = "c" * 64
        compose.run.return_value = Namespace(stdout=native + "\n")
        target.run.return_value = Namespace(stdout=json.dumps({
            "operator_metrics": {"group_commit": {"enabled": True, "commits_by_members_1_to_4": [4, 3, 2, 1]}},
        }))
        self.assertEqual([4, 3, 2, 1], tc.read_group_counts(target, compose, "batch", "target-mysql"))
        compose.run.assert_called_once_with("ps", "-q", "native-mysql")
        call = target.run.call_args
        self.assertIn("container:" + native, call.args)
        self.assertIn(tc.GROUP_METRICS_IMAGE, call.args)
        self.assertIn('"X-Durable-Workflow-Control-Plane-Version": "2"', tc.GROUP_METRICS_PROBE)
        self.assertNotIn(tc.NATIVE_TOKEN, call.args)
        self.assertEqual(tc.NATIVE_TOKEN, call.kwargs["input_text"])
        with self.assertRaisesRegex(RuntimeError, "did not reflect the selected commit grouping mode"):
            tc.read_group_counts(target, compose, "baseline", "target-mysql")

    def test_can_summarize_an_incomplete_campaign(self):
        summary = tc.group_commit_summary(self.config, {}, [], ["build failed"])
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            (output / "summary.json").write_text(json.dumps(summary))
            self.assertEqual(0, tc.summarize_command(Namespace(output=directory)))
            rebuilt = json.loads((output / "summary.json").read_text())
            self.assertFalse(rebuilt["usable"])
            self.assertEqual(["build failed"], rebuilt["failures"])
            self.assertIsNone(rebuilt["races"]["five-steps"]["batch_to_baseline"])

    def test_rebuilt_summary_keeps_idle_observation_separate_from_timed_repetitions(self):
        idle = rep(0.25)
        self.slots[0]["idle"] = idle
        summary = tc.group_commit_summary(self.config, {}, self.slots, [])
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            (output / "summary.json").write_text(json.dumps(summary))
            reps = output / "reps"
            reps.mkdir()
            for index, entry in enumerate(self.slots[0]["reps"], 1):
                (reps / f"five-steps-0-native-mysql-rep{index}.json").write_text(json.dumps(entry))
            self.assertEqual(0, tc.summarize_command(Namespace(output=directory)))
            rebuilt = json.loads((output / "summary.json").read_text())
        first = rebuilt["races"]["five-steps"]["slots"][0]
        self.assertEqual(idle, first["idle"])
        self.assertEqual(3, first["summary"]["clean_reps"])


class SourceComparisonTest(unittest.TestCase):
    def setUp(self):
        self.config = {"races": ["five-steps"], "reps": 3, "drift_threshold": 0.1,
                       "system_order": ["native-mysql"] * 4, "native_source_abba": True}
        self.images = {"baseline": {"sha": "a" * 40, "id": "sha256:" + "a" * 64},
                       "candidate": {"sha": "b" * 40, "id": "sha256:" + "b" * 64}}
        self.arms = []
        for index, name in enumerate(tc.SOURCE_ORDER):
            result = slot("five-steps", index, "native-mysql", [4 if name == "baseline" else 3] * 3)
            result.update(variant=name, native_source_sha=self.images[name]["sha"],
                          observed_image_id=self.images[name]["id"])
            self.arms.append(result)

    def summary(self):
        return tc.source_comparison_summary(self.config, {"source_images": self.images}, self.arms, [])

    def test_compares_exact_source_arms_and_withholds_medians_on_drift(self):
        summary = self.summary()
        self.assertTrue(summary["usable"])
        self.assertFalse(summary["publishable"])
        self.assertEqual({"wall_seconds": 0.75, "p95_seconds": 0.75},
                         summary["races"]["five-steps"]["candidate_to_baseline"])
        self.arms[-1]["reps"] = [rep(5)] * 3
        drift = self.summary()
        self.assertFalse(drift["usable"])
        self.assertEqual({}, drift["races"]["five-steps"]["candidate_to_baseline"])

    def test_refuses_an_arm_with_the_wrong_running_image(self):
        self.arms[1]["observed_image_id"] = self.images["baseline"]["id"]
        evidence = self.summary()
        self.assertFalse(evidence["usable"])
        self.assertIn("slot 1 lacks exact source and image evidence", evidence["races"]["five-steps"]["reasons"])

    def test_slot_checks_running_image_before_starting_the_worker(self):
        target_compose = Mock()
        target_compose.volumes.return_value = []
        target_compose.run.return_value = Namespace(stdout="a" * 64)
        driver_compose = Mock()
        driver_compose.run.return_value = Namespace(stdout="")
        target = Mock()
        target.run.return_value = Namespace(stdout=self.images["baseline"]["id"])
        record = self.arms[1] | {"system": "native-mysql", "native_image": "dw-race/native:candidate",
                                 "expected_image_id": self.images["candidate"]["id"]}
        config = self.config | {"local_stand_in": False}
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.object(tc, "Compose", side_effect=[target_compose, driver_compose]) as compose,
            patch.object(tc, "compose_image_errors", return_value=[]),
            patch.object(tc, "durability_errors", return_value=[]),
            patch.object(tc, "wait_for_idle_hosts"),
        ):
            output = Path(directory)
            (output / "logs").mkdir()
            with self.assertRaisesRegex(RuntimeError, "does not match the selected source image"):
                tc.run_slot(record, Namespace(), config, Mock(), target, {"temporal": {"ref": "temporal"}},
                            {"dw-race/native:candidate"}, {"DW_RACE_LOADGEN_IMAGE": "loadgen"}, "test", output, {})
        self.assertEqual("dw-race/native:candidate", compose.call_args_list[0].args[3]["DW_RACE_NATIVE_IMAGE"])
        self.assertFalse(any(call.args[0] == "up" for call in driver_compose.run.call_args_list))

    def test_source_slot_runs_measured_repetitions_without_experiment_counters(self):
        image = self.images["candidate"]["id"]
        record = self.arms[1] | {"native_image": "dw-race/native:candidate", "expected_image_id": image, "reps": []}
        config = self.config | {"local_stand_in": False, "workers": 1, "warmup_workflows": 20, "workflows": 200,
                                "start_concurrency": 1, "native_close_observation": tc.NATIVE_CLOSE_OBSERVATION}
        args = Namespace(target_address="127.0.0.1", native_port=8080, rep_timeout=30)
        target = Mock()
        target.run.return_value = Namespace(stdout=image)
        target_compose = Mock()
        target_compose.volumes.return_value = []
        target_compose.run.side_effect = lambda command, *args, **kwargs: Namespace(
            stdout={"ps": "a" * 64, "exec": "1\t1\t1\n"}.get(command, ""),
        )
        driver_compose = Mock()
        batches = []

        def driver_run(command, *arguments, **options):
            if command == "run":
                batch = arguments[arguments.index("--id-prefix") + 1].rsplit("-", 1)[-1]
                batches.append(batch)
                return Namespace(stdout=json.dumps(rep(4)), stderr="")
            return Namespace(stdout="worker" if command == "ps" else "")

        driver_compose.run.side_effect = driver_run
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.object(tc, "Compose", side_effect=[target_compose, driver_compose]),
            patch.object(tc, "compose_image_errors", return_value=[]),
            patch.object(tc, "durability_errors", return_value=[]),
            patch.object(tc, "wait_for_idle_hosts"),
            patch.object(tc.time, "sleep"),
            patch.object(tc, "read_group_counts", side_effect=AssertionError("source mode has no group-commit image")),
            patch.object(tc, "read_instance_counts", side_effect=AssertionError("source mode has no scoped-write image")),
        ):
            output = Path(directory)
            (output / "logs").mkdir()
            (output / "reps").mkdir()
            tc.run_slot(record, args, config, Mock(), target, {"temporal": {"ref": "temporal"}}, set(),
                        {"DW_RACE_LOADGEN_IMAGE": "loadgen"}, "test", output, {})
        self.assertEqual(["idle", "warmup", "rep1", "rep2", "rep3"], batches)
        self.assertEqual([rep(4) | {"name": name, "target_cpu": None} for name in ("rep1", "rep2", "rep3")], record["reps"])
        self.assertEqual(image, record["observed_image_id"])


class LongStepsTest(unittest.TestCase):
    def test_long_steps_has_its_own_fixed_workload(self):
        config = {"workflows": 200, "warmup_workflows": 20}
        self.assertEqual((20, 2, 900), tc.race_workload("long-steps", config, 300))
        self.assertEqual((200, 20, 300), tc.race_workload("five-steps", config, 300))
        self.assertEqual("race.long_steps", tc.RACES["long-steps"])
        self.assertNotIn("long-steps", tc.DEFAULT_RACES)

    def test_the_php_worker_registers_a_hundred_step_workflow(self):
        worker = (ROOT / "benchmarks/temporal-compare/workers/sdk-php/worker.php").read_text()
        self.assertIn("const LONG_RACE_STEPS = 100;", worker)
        self.assertIn("#[Workflow('race.long_steps')]", worker)
        self.assertIn("LongStepsWorkflow::class", worker)
        roadrunner = (ROOT / "benchmarks/temporal-compare/workers/roadrunner/worker.php").read_text()
        self.assertNotIn("race.long_steps", roadrunner)


class InstanceTransitionsTest(unittest.TestCase):
    def setUp(self):
        self.config = {"races": list(tc.DEFAULT_RACES), "reps": 3, "workflows": 200,
                       "drift_threshold": 0.1, "system_order": ["native-mysql"] * 4,
                       "instance_transition_abba": True}
        self.slots = []
        for race in self.config["races"]:
            for index, variant in enumerate(tc.INSTANCE_TRANSITIONS_ORDER):
                seconds = 4 if variant == "baseline" else 3
                record = slot(race, index, "native-mysql", [seconds] * 3)
                record.update(variant=variant, idle_samples=[0.5] * tc.INSTANCE_IDLE_REPS)
                if variant == "scoped":
                    record["instance_transition_commits"] = dict(zip(tc.INSTANCE_METRICS, [2600, 590]))
                self.slots.append(record)

    def test_acceptance_binds_both_workloads_to_scoped_commit_and_latency_evidence(self):
        summary = tc.instance_transition_summary(self.config, {}, self.slots, [])
        self.assertTrue(summary["usable"])
        self.assertTrue(summary["passes_performance_target"])
        self.assertFalse(summary["publishable"])
        self.assertEqual({"median_seconds": 0.75, "p95_seconds": 0.75, "idle_p95_seconds": 1.0},
                         summary["races"]["five-steps"]["ratios_scoped_to_baseline"])
        self.slots[1]["idle_samples"][-1] = 1.5
        slower = tc.instance_transition_summary(self.config, {}, self.slots, [])
        self.assertTrue(slower["usable"])
        self.assertFalse(slower["passes_performance_target"])
        self.slots[1]["instance_transition_commits"][tc.INSTANCE_METRICS[0]] = 2399
        incomplete = tc.instance_transition_summary(self.config, {}, self.slots, [])
        self.assertFalse(incomplete["usable"])
        self.assertEqual({}, incomplete["races"]["five-steps"]["ratios_scoped_to_baseline"])

    def test_remote_only_summary_has_no_local_verdict(self):
        config = self.config | {"races": ["five-steps"]}
        summary = tc.instance_transition_summary(config, {}, self.slots, [])
        self.assertEqual(["five-steps"], list(summary["races"]))
        self.assertTrue(summary["passes_performance_target"])
        self.assertFalse(summary["publishable"])
        self.assertIn("passes for five-steps", tc.render_instance_transition_summary(summary))

    def test_metrics_required_in_scope_only_and_monotonic(self):
        target = Mock()
        compose = Mock()
        compose.run.return_value = Namespace(stdout="c" * 64)
        target.run.return_value = Namespace(stdout=json.dumps({
            "operator_metrics": {"experimental_instance_transitions": dict(zip(tc.INSTANCE_METRICS, [200, 10]))},
        }))
        self.assertEqual([200, 10], tc.read_instance_counts(target, compose, "scoped", "target-mysql"))
        with self.assertRaisesRegex(RuntimeError, "did not reflect the selected instance transition mode"):
            tc.read_instance_counts(target, compose, "baseline", "target-mysql")
        target.run.return_value = Namespace(stdout=json.dumps({"operator_metrics": {}}))
        self.assertIsNone(tc.read_instance_counts(target, compose, "baseline", "target-mysql"))
        with self.assertRaisesRegex(RuntimeError, "did not reflect the selected instance transition mode"):
            tc.read_instance_counts(target, compose, "scoped", "target-mysql")

    def run_scoped_slot(self, race, count_samples, calls):
        counts = iter(count_samples)
        target_compose = Mock()
        target_compose.volumes.return_value = []
        target_compose.run.return_value = Namespace(stdout="1\t1\t1\n")
        driver_compose = Mock()

        def driver_run(*command, **options):
            if command[0] == "run":
                name = command[command.index("--id-prefix") + 1].rsplit("-", 1)[-1]
                count = int(command[command.index("--workflows") + 1])
                calls.append((name, count))
                return Namespace(stdout=json.dumps(rep(0.5)), stderr="")
            return Namespace(stdout="worker" if command[0] == "ps" else "")

        def read_counts(*args):
            calls.append("counters")
            return next(counts)

        driver_compose.run.side_effect = driver_run
        config = {**self.config, "local_stand_in": False, "workers": 1, "warmup_workflows": 20,
                  "start_concurrency": 1, "native_close_observation": tc.NATIVE_CLOSE_OBSERVATION}
        args = Namespace(target_address="127.0.0.1", native_port=8080, rep_timeout=30)
        record = {"race": race, "slot": 1, "system": "native-mysql", "variant": "scoped", "reps": []}
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.object(tc, "Compose", side_effect=[target_compose, driver_compose]),
            patch.object(tc, "compose_image_errors", return_value=[]),
            patch.object(tc, "durability_errors", return_value=[]),
            patch.object(tc, "wait_for_idle_hosts"),
            patch.object(tc.time, "sleep"),
            patch.object(tc, "read_instance_counts", side_effect=read_counts),
        ):
            output = Path(directory)
            (output / "logs").mkdir()
            (output / "reps").mkdir()
            tc.run_slot(record, args, config, Mock(), Mock(), {"temporal": {"ref": "temporal"}}, set(),
                        {"DW_RACE_LOADGEN_IMAGE": "loadgen"}, "test", output, {})
        return record

    def test_slot_warms_before_idle_and_counts_only_timed_repetitions(self):
        calls = []
        record = self.run_scoped_slot("five-steps", ([0, 2], [5, 2], [7, 2], [3007, 2]), calls)
        self.assertEqual(["counters", ("warmup", 20), "counters", ("idle1", 1), ("idle2", 1), ("idle3", 1), ("idle4", 1),
                          ("idle5", 1), "counters", ("rep1", 200), ("rep2", 200), ("rep3", 200), "counters"], calls)
        self.assertEqual(dict(zip(tc.INSTANCE_METRICS, [5, 0])), record["warmup_instance_transition_commits"])
        self.assertEqual([0.45] * 5, record["idle_samples"])
        self.assertEqual(dict(zip(tc.INSTANCE_METRICS, [3000, 0])), record["instance_transition_commits"])

    def test_scoped_local_warmup_stops_before_timing_when_only_remote_counter_moves(self):
        calls = []
        with self.assertRaisesRegex(tc.InstanceTransitionPreflightError, "did not advance local_completions_committed"):
            self.run_scoped_slot("five-local-steps", ([0, 0], [9, 0]), calls)
        self.assertEqual(["counters", ("warmup", 20), "counters"], calls)


@unittest.skipUnless(shutil.which("jq") and shutil.which("ssh-keygen") and shutil.which("bash"), "needs bash, jq and ssh-keygen")
def commit_native_source(repository: Path, files: dict[str, str], message: str) -> str:
    """Commit a stand-in Native crate tree and return its full SHA."""
    git = ["git", "-C", str(repository), "-c", "user.name=Test", "-c", "user.email=test@example.invalid"]
    for path in repository.iterdir():
        if path.name != ".git":
            shutil.rmtree(path) if path.is_dir() else path.unlink()
    for name, text in files.items():
        (repository / name).parent.mkdir(parents=True, exist_ok=True)
        (repository / name).write_text(text)
    subprocess.run([*git, "add", "--all"], check=True)
    subprocess.run([*git, "commit", "--quiet", "--allow-empty", "-m", message], check=True)
    return subprocess.run([*git, "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()


class VariantSourceTest(unittest.TestCase):
    def source(self, files: dict[str, str]) -> Path:
        directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        for name, text in files.items():
            (directory / name).parent.mkdir(parents=True, exist_ok=True)
            (directory / name).write_text(text)
        return directory

    def test_compose_files_set_the_switch_the_guard_checks(self):
        for experiment, (name, compose) in tc.VARIANT_SWITCHES.items():
            with self.subTest(experiment=experiment):
                self.assertIn(f"{name}:", compose.read_text())

    def test_accepts_only_a_source_that_reads_the_selected_switch(self):
        reads = self.source({"src/runtime/store.rs": 'let on = crate::settings::flag("DW_MYSQL_GROUP_COMMIT", false);\n'})
        self.assertEqual([], tc.variant_switch_errors(reads, "group-commit"))
        self.assertEqual(["src/runtime/store.rs"], tc.variant_switch_readers(reads, "DW_MYSQL_GROUP_COMMIT"))
        errors = tc.variant_switch_errors(reads, "instance-transitions")
        self.assertEqual(1, len(errors))
        self.assertIn("never reads DW_NATIVE_INSTANCE_TRANSITIONS", errors[0])

    def test_a_name_registered_or_mentioned_without_a_read_is_refused(self):
        # The list of settings, a comment and a test's set_var are not reads.
        mentioned = self.source({
            "src/settings.rs": '("DW_NATIVE_INSTANCE_TRANSITIONS", Flag),\n',
            "src/runtime/mod.rs": '// DW_NATIVE_INSTANCE_TRANSITIONS=1 enables it.\nstd::env::set_var("DW_NATIVE_INSTANCE_TRANSITIONS", "1");\n',
            "docs/locking.md": 'std::env::var("DW_NATIVE_INSTANCE_TRANSITIONS")\n',
        })
        self.assertTrue(tc.variant_switch_errors(mentioned, "instance-transitions"))

    def test_reads_the_former_rust_crate_layout_and_refuses_a_tree_without_a_crate(self):
        legacy = self.source({"rust/src/runtime/scoped.rs": 'std::env::var_os( "DW_NATIVE_INSTANCE_TRANSITIONS" )\n'})
        self.assertEqual([], tc.variant_switch_errors(legacy, "instance-transitions"))
        empty = self.source({"README.md": "no crate\n"})
        self.assertIn("no Native crate source", tc.variant_switch_errors(empty, "group-commit")[0])

    def test_check_command_reports_the_readers_and_refuses_a_missing_switch(self):
        reads = self.source({"src/runtime/scoped.rs": 'std::env::var("DW_NATIVE_INSTANCE_TRANSITIONS")\n'})
        script = ROOT / "scripts/perf/temporal_compare.py"
        command = [sys.executable, "-I", str(script), "check", "--variant-source", str(reads), "--experiment"]
        passed = subprocess.run([*command, "instance-transitions"], capture_output=True, text=True, timeout=60)
        self.assertEqual(0, passed.returncode, passed.stderr)
        self.assertIn("DW_NATIVE_INSTANCE_TRANSITIONS is read by src/runtime/scoped.rs", passed.stdout)
        refused = subprocess.run([*command, "group-commit"], capture_output=True, text=True, timeout=60)
        self.assertEqual(2, refused.returncode)
        self.assertIn("never reads DW_MYSQL_GROUP_COMMIT", refused.stderr)

    def test_run_refuses_a_paired_source_without_its_switch_before_writing_output(self):
        source = self.source({"src/main.rs": "fn main() {}\n"})
        output = Path(self.enterContext(tempfile.TemporaryDirectory())) / "out"
        argv = ["run", "--output", str(output), "--native-source", str(source), "--backends", "mysql",
                "--reps", "3", "--workflows", "200", "--target-docker-host", "ssh://perf@10.0.0.2",
                "--target-bind", "10.0.0.2", "--target-address", "10.0.0.2", "--group-commit-abba"]
        args = tc.parse_args(argv)
        with self.assertRaises(SystemExit) as refused:
            tc.run_command(args)
        self.assertIn("never reads DW_MYSQL_GROUP_COMMIT", str(refused.exception))
        self.assertFalse(output.exists())


class ControllerTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # A local stand-in for the Server repository: one commit reads both
        # variant switches, a later one (like main) reads neither.
        cls.repository_directory = tempfile.TemporaryDirectory()
        repository = Path(cls.repository_directory.name)
        subprocess.run(["git", "init", "--quiet", str(repository)], check=True)
        cls.VARIANT_SHA = commit_native_source(repository, {
            "src/runtime/writer_queue.rs": 'std::env::var("DW_MYSQL_GROUP_COMMIT")\n',
            "src/runtime/scoped_transitions.rs": 'std::env::var("DW_NATIVE_INSTANCE_TRANSITIONS")\n',
        }, "variants")
        cls.MAIN_SHA = commit_native_source(repository, {
            "src/settings.rs": '"DW_MYSQL_GROUP_COMMIT"\n',
            "README.md": "main\n",
        }, "main")
        cls.REPOSITORY = repository

    @classmethod
    def tearDownClass(cls):
        cls.repository_directory.cleanup()

    def run_controller(self, mode: str = "race", *, controller: Path = CONTROLLER, **env) -> subprocess.CompletedProcess[str]:
        with tempfile.TemporaryDirectory() as directory:
            base = {
                key: value for key, value in os.environ.items()
                if key in ("PATH", "HOME", "LANG", "TMPDIR")
            }
            return subprocess.run(
                ["bash", str(controller), mode],
                env={
                    **base,
                    "DW_RACE_DRY_RUN": "1",
                    # Unroutable: a dry run must never reach it.
                    "VULTR_API_BASE": "http://127.0.0.1:9/unused",
                    "GITHUB_SHA": "a" * 40,
                    "GITHUB_RUN_ID": "42",
                    "GITHUB_RUN_ATTEMPT": "1",
                    "DW_RACE_ARTIFACT_DIR": directory,
                    "DW_RACE_SERVER_REPOSITORY": str(self.REPOSITORY),
                    **env,
                },
                text=True, capture_output=True, timeout=60,
            )

    def test_a_refused_call_logs_vultr_error_body_without_the_key(self):
        import http.server
        import threading

        key = "VULTRKEY" + "x" * 28
        served = []

        class Refuse(http.server.BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802 - http.server naming
                served.append(self.path)
                body = json.dumps({"error": f"Unauthorized IP address: 203.0.113.9 for {key}", "status": 403}).encode()
                self.send_response(403)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        server = http.server.HTTPServer(("127.0.0.1", 0), Refuse)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            result = self.run_controller(
                "cleanup",
                DW_RACE_DRY_RUN="0",
                VULTR_API_KEY=key,
                VULTR_API_BASE=f"http://127.0.0.1:{server.server_address[1]}/v2",
            )
        finally:
            server.shutdown()
        output = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, output)
        self.assertTrue(served and served[0].startswith("/v2/instances?"), served)
        self.assertIn("Vultr API GET /instances answered HTTP 403", output)
        self.assertIn("Unauthorized IP address: 203.0.113.9", output)
        self.assertIn("<redacted>", output)
        self.assertNotIn(key, output)

    def test_dry_run_prints_create_delete_and_verify_calls(self):
        result = self.run_controller()
        output = result.stdout + result.stderr
        self.assertEqual(0, result.returncode, output)
        self.assertIn("worst case: VM lifetime cap 180 min -> 3 billed h -> $0.321 (limit $0.35)", output)
        self.assertIn("deletion is verified by the cap and at least 10 min before the 210-min job timeout", output)
        self.assertIn("Deadlines: race by", output)
        self.assertIn("every VM: pause guest package timers and drain existing package work", output)
        self.assertNotIn("manual startup", output)
        self.assertLess(output.index("Deadlines: race by"), output.index("POST /vpcs"))
        self.assertIn("DRY-RUN Vultr API: POST /vpcs", output)
        self.assertEqual(2, output.count("DRY-RUN Vultr API: POST /instances "))
        self.assertIn('"plan":"vhp-2c-4gb-amd"', output)
        self.assertIn('"plan":"vhp-4c-8gb-amd"', output)
        self.assertIn('"tags":["dw-temporal-compare","dw-temporal-compare-42-1"]', output)
        for role in ("target", "driver"):
            self.assertIn(f"DRY-RUN Vultr API: DELETE /instances/dry-run-{role}", output)
            self.assertIn(f"DRY-RUN Vultr API: GET /instances?label=dw-temporal-compare-42-1-{role}", output)
        self.assertIn("DRY-RUN Vultr API: DELETE /vpcs/dry-run-vpc", output)
        self.assertLess(output.index("POST /instances"), output.index("DELETE /instances"))
        self.assertLess(output.index("DELETE /instances/dry-run-driver"), output.index("DELETE /vpcs/dry-run-vpc"))

    def test_group_commit_experiment_is_manual_and_bounded(self):
        experiment = {"DW_RACE_GROUP_COMMIT_ABBA": "1", "GITHUB_EVENT_NAME": "workflow_dispatch",
                      "DW_RACE_SERVER_REF": self.VARIANT_SHA, "DW_RACE_BACKENDS": "mysql",
                      "DW_RACE_REPS": "3", "DW_RACE_MAX_VM_MINUTES": "120"}
        result = self.run_controller(**experiment)
        output = result.stdout + result.stderr
        self.assertEqual(0, result.returncode, output)
        self.assertIn("expected: 92 min", output)
        self.assertIn("worst case: VM lifetime cap 120 min -> 2 billed h -> $0.214 (limit $0.35)", output)
        self.assertIn("--group-commit-abba --cargo-build-jobs 2", output)
        self.assertEqual(2, output.count("DRY-RUN Vultr API: POST /instances "))
        for role in ("target", "driver"):
            self.assertIn(f"DRY-RUN Vultr API: GET /instances?label=dw-temporal-compare-42-1-{role}", output)
        for override, expected in (
            ({"GITHUB_EVENT_NAME": "schedule"}, "needs a manual dispatch"),
            ({"DW_RACE_SERVER_REF": ""}, "explicit Native source SHA"),
            ({"DW_RACE_REPS": "5"}, "requires the reviewed MySQL A/B/B/A"),
            ({"DW_RACE_MAX_SPEND_USD": "0.40"}, "ceiling of $0.35"),
        ):
            refused = self.run_controller(**(experiment | override))
            self.assertEqual(2, refused.returncode)
            self.assertIn(expected, refused.stderr)
            self.assertNotIn("POST /vpcs", refused.stderr)

    def test_paired_experiment_refuses_a_source_without_its_switch_before_provisioning(self):
        # Server #1683: runs 49192979354 and 49192996633 raced main, which
        # reads neither switch, and paid for baseline-only slots.
        for flag, experiment in (("DW_RACE_GROUP_COMMIT_ABBA", "group-commit"),
                                 ("DW_RACE_INSTANCE_TRANSITION_ABBA", "instance-transitions")):
            for ref, expected in ((self.MAIN_SHA, f"does not read the {experiment} switch"),
                                  ("c" * 40, f"Could not fetch Native source {'c' * 40}")):
                with self.subTest(experiment=experiment, ref=ref):
                    refused = self.run_controller(**{flag: "1"}, GITHUB_EVENT_NAME="workflow_dispatch",
                                                  DW_RACE_SERVER_REF=ref, DW_RACE_BACKENDS="mysql",
                                                  DW_RACE_REPS="3", DW_RACE_MAX_VM_MINUTES="120")
                    output = refused.stdout + refused.stderr
                    self.assertEqual(2, refused.returncode, output)
                    self.assertIn(expected, refused.stderr)
                    self.assertNotIn("POST /vpcs", output)
                    self.assertNotIn("POST /instances", output)
        accepted = self.run_controller(DW_RACE_GROUP_COMMIT_ABBA="1", GITHUB_EVENT_NAME="workflow_dispatch",
                                       DW_RACE_SERVER_REF=self.VARIANT_SHA, DW_RACE_BACKENDS="mysql",
                                       DW_RACE_REPS="3", DW_RACE_MAX_VM_MINUTES="120")
        self.assertEqual(0, accepted.returncode, accepted.stderr)
        self.assertIn("DW_MYSQL_GROUP_COMMIT is read by src/runtime/writer_queue.rs", accepted.stdout)

    def test_instance_transition_experiment_keeps_the_manual_and_spend_gates(self):
        experiment = {"DW_RACE_INSTANCE_TRANSITION_ABBA": "1", "GITHUB_EVENT_NAME": "workflow_dispatch",
                      "DW_RACE_SERVER_REF": self.VARIANT_SHA, "DW_RACE_BACKENDS": "mysql",
                      "DW_RACE_REPS": "3", "DW_RACE_MAX_VM_MINUTES": "120"}
        result = self.run_controller(**experiment)
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertIn("expected: 94 min", result.stdout + result.stderr)
        self.assertIn("--instance-transition-abba --cargo-build-jobs 2", result.stderr)
        self.assertIn("-> 2 billed h -> $0.250 (limit $0.35)", result.stdout)
        self.assertIn("one possible replacement adds one billed target hour ($0.036)", result.stdout)
        self.assertIn("manual startup: pause guest package timers", result.stdout + result.stderr)
        check = "Instance-transition worker preflight passed: published PHP SDK 3.70.0"
        self.assertIn(check, result.stdout)
        for override in ({"GITHUB_EVENT_NAME": "schedule"}, {"DW_RACE_GROUP_COMMIT_ABBA": "1"},
                         {"DW_RACE_MAX_SPEND_USD": "0.40"}, {"DW_RACE_MAX_SPEND_USD": "0.24"}):
            refused = self.run_controller(**(experiment | override))
            self.assertEqual(2, refused.returncode)
            self.assertNotIn("POST /vpcs", refused.stdout + refused.stderr)

    def test_instance_transition_admits_only_the_proven_remote_arm_on_its_own(self):
        experiment = {"DW_RACE_INSTANCE_TRANSITION_ABBA": "1", "GITHUB_EVENT_NAME": "workflow_dispatch",
                      "DW_RACE_SERVER_REF": self.VARIANT_SHA, "DW_RACE_BACKENDS": "mysql",
                      "DW_RACE_REPS": "3", "DW_RACE_MAX_VM_MINUTES": "120"}
        result = self.run_controller(**experiment, DW_RACE_RACES="five-steps")
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertIn("expected: 67 min (five-steps; mysql; 3 reps x 200 workflows)", result.stdout)
        self.assertIn("--races five-steps --backends mysql", result.stderr)
        refusal = self.run_controller(**experiment, DW_RACE_RACES="five-local-steps")
        self.assertEqual(2, refusal.returncode, refusal.stderr)
        self.assertNotIn("POST /vpcs", refusal.stderr)

    def test_source_comparison_binds_two_exact_shas_under_one_quiet_target_plan(self):
        experiment = {"DW_RACE_BASELINE_SERVER_REF": "c" * 40, "GITHUB_EVENT_NAME": "workflow_dispatch",
                      "DW_RACE_SERVER_REF": "b" * 40, "DW_RACE_BACKENDS": "mysql",
                      "DW_RACE_REPS": "3", "DW_RACE_MAX_VM_MINUTES": "180", "DW_RACE_MAX_SPEND_USD": "0.40"}
        result = self.run_controller(**experiment)
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertIn("baseline checkout " + "c" * 40, result.stderr)
        self.assertIn("--baseline-native-source ~/server-baseline", result.stderr)
        self.assertIn("-> 3 billed h -> $0.357 (limit $0.40)", result.stdout)
        self.assertIn("manual startup: pause guest package timers", result.stderr)
        for override in (
            {"GITHUB_EVENT_NAME": "schedule"},
            {"DW_RACE_BASELINE_SERVER_REF": "latest"},
            {"DW_RACE_BASELINE_SERVER_REF": "b" * 40},
            {"DW_RACE_SERVER_REF": ""},
            {"DW_RACE_INSTANCE_TRANSITION_ABBA": "1"},
            {"DW_RACE_MAX_SPEND_USD": "0.35"},
            {"DW_RACE_MAX_SPEND_USD": "0.41"},
        ):
            result = self.run_controller(**(experiment | override))
            self.assertEqual(2, result.returncode, (override, result.stderr))
            self.assertNotIn("POST /vpcs", result.stderr)

    def test_long_steps_runs_only_in_the_source_comparison(self):
        experiment = {"DW_RACE_BASELINE_SERVER_REF": "c" * 40, "GITHUB_EVENT_NAME": "workflow_dispatch",
                      "DW_RACE_SERVER_REF": "b" * 40, "DW_RACE_BACKENDS": "mysql",
                      "DW_RACE_REPS": "3", "DW_RACE_MAX_VM_MINUTES": "180", "DW_RACE_MAX_SPEND_USD": "0.40",
                      "DW_RACE_RACES": "long-steps"}
        result = self.run_controller(**experiment)
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertIn("expected: 127 min (long-steps; mysql; 3 reps x 200 workflows)", result.stdout)
        self.assertIn("--races long-steps --backends mysql", result.stderr)
        crowded = self.run_controller(**(experiment | {"DW_RACE_RACES": "five-steps,five-local-steps,long-steps"}))
        self.assertEqual(2, crowded.returncode, crowded.stderr)
        self.assertIn("exceeds DW_RACE_MAX_VM_MINUTES=180", crowded.stdout + crowded.stderr)
        for override in ({"DW_RACE_BASELINE_SERVER_REF": ""}, {"DW_RACE_RACES": "long-steps,long-steps"}):
            refused = self.run_controller(**(experiment | override))
            self.assertEqual(2, refused.returncode, (override, refused.stderr))
            self.assertNotIn("POST /vpcs", refused.stdout + refused.stderr)
        plain = self.run_controller(DW_RACE_RACES="five-steps,long-steps")
        self.assertEqual(2, plain.returncode, plain.stderr)
        self.assertIn("long-steps runs only in a Native source A/B/B/A comparison.", plain.stdout + plain.stderr)

    def test_instance_transition_refuses_the_nightly_worker_before_provisioning(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scripts = root / "scripts/perf"
            scripts.mkdir(parents=True)
            for name in (CONTROLLER.name, "temporal_compare.py", "perf_common.py"):
                shutil.copyfile(CONTROLLER.parent / name, scripts / name)
            mistaken_worker = root / "benchmarks/temporal-compare/workers/sdk-php-v2"
            mistaken_worker.mkdir(parents=True)
            shutil.copyfile(tc.php_worker_directory(paired=False) / tc.COMPOSER_LOCK,
                            mistaken_worker / tc.COMPOSER_LOCK)
            result = self.run_controller(
                controller=scripts / CONTROLLER.name,
                DW_RACE_INSTANCE_TRANSITION_ABBA="1", GITHUB_EVENT_NAME="workflow_dispatch",
                DW_RACE_SERVER_REF="b" * 40, DW_RACE_BACKENDS="mysql",
                DW_RACE_REPS="3", DW_RACE_MAX_VM_MINUTES="120",
            )
        self.assertEqual(2, result.returncode)
        self.assertIn("qualified for v2 and local activities", result.stderr)
        self.assertNotIn("POST /vpcs", result.stdout + result.stderr)
        self.assertNotIn("POST /instances", result.stdout + result.stderr)

    def test_instance_transition_replaces_only_one_busy_target_after_verified_deletion(self):
        experiment = {
            "DW_RACE_INSTANCE_TRANSITION_ABBA": "1", "GITHUB_EVENT_NAME": "workflow_dispatch",
            "DW_RACE_SERVER_REF": self.VARIANT_SHA, "DW_RACE_BACKENDS": "mysql",
            "DW_RACE_REPS": "3", "DW_RACE_MAX_VM_MINUTES": "120",
        }
        for busy, status in (("1", 0), ("2", 2)):
            with self.subTest(busy=busy):
                result = self.run_controller(**experiment, DW_RACE_DRY_RUN_BUSY_TARGETS=busy)
                output = result.stdout + result.stderr
                self.assertEqual(status, result.returncode, output)
                self.assertEqual(3, output.count("DRY-RUN Vultr API: POST /instances "))
                deleted = output.index("Verified Vultr instances dry-run-target")
                replacement = output.index("Creating target-retry VM")
                self.assertLess(deleted, replacement)
                self.assertIn("Verified Vultr instances dry-run-retry", output)
                if status:
                    self.assertIn("Replacement target failed the idle preflight.", result.stderr)
        refused = self.run_controller(**experiment, DW_RACE_DRY_RUN="0", DW_RACE_DRY_RUN_BUSY_TARGETS="1")
        self.assertEqual(2, refused.returncode)
        self.assertIn("Simulated busy targets require a dry run", refused.stderr)
        self.assertNotIn("POST /instances", refused.stdout + refused.stderr)

    def test_refuses_when_worst_case_exceeds_the_spend_cap(self):
        result = self.run_controller(DW_RACE_MAX_SPEND_USD="0.30")
        self.assertEqual(2, result.returncode)
        self.assertIn("Refusing to start: worst-case cost $0.321 exceeds", result.stderr)
        self.assertNotIn("POST /vpcs", result.stderr)

    def test_one_vcpu_target_is_cheaper(self):
        result = self.run_controller(DW_RACE_TARGET_PLAN="vhp-1c-2gb-amd")
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertIn("-> 3 billed h -> $0.267", result.stdout)

    def test_refuses_unexpected_plans_and_inputs_before_any_call(self):
        cases = {
            "DW_RACE_TARGET_PLAN": ("vhp-8c-16gb-amd", "Refusing unexpected target plan"),
            "DW_RACE_REPS": ("50", "DW_RACE_REPS must be between 1 and 9"),
            "DW_RACE_SERVER_REF": ("main", "full lowercase commit SHA"),
            "DW_RACE_BACKENDS": ("sqlite;rm", "subset of sqlite,mysql,pgsql"),
            "DW_RACE_MAX_VM_MINUTES": ("600", "between 60 and 240"),
        }
        for name, (value, message) in cases.items():
            result = self.run_controller(**{name: value})
            self.assertEqual(2, result.returncode, name)
            self.assertIn(message, result.stderr, name)
            self.assertNotIn("DRY-RUN Vultr API", result.stderr, name)

    def test_refuses_duplicate_races_or_backends(self):
        for name, value in (("DW_RACE_RACES", "five-steps,five-steps"), ("DW_RACE_BACKENDS", "sqlite,mysql,sqlite")):
            result = self.run_controller(**{name: value})
            self.assertEqual(2, result.returncode, name)
            self.assertIn("Refusing duplicate entries", result.stderr)
            self.assertNotIn("DRY-RUN Vultr API", result.stderr)

    def test_refuses_a_job_timeout_that_would_cut_off_the_exit_trap(self):
        result = self.run_controller(DW_RACE_JOB_TIMEOUT_MINUTES="185")
        self.assertEqual(2, result.returncode)
        self.assertIn("DW_RACE_JOB_TIMEOUT_MINUTES must be at least", result.stderr)

    def test_a_failed_listing_fails_cleanup_loudly(self):
        for failing in ("GET /instances?", "GET /vpcs?"):
            with self.subTest(failing):
                result = self.run_controller("cleanup", DW_RACE_CLEANUP_RUN="42-1", DW_RACE_DRY_RUN_FAIL=failing)
                self.assertNotEqual(0, result.returncode, result.stderr)
                self.assertIn("simulated failure", result.stderr)
                self.assertIn("ERROR: Could not list Vultr instances and VPCs", result.stderr)
                result = self.run_controller("cleanup", DW_RACE_DRY_RUN_FAIL=failing)
                self.assertNotEqual(0, result.returncode, result.stderr)

    def test_a_failed_listing_stops_a_race_before_any_vm_is_created(self):
        result = self.run_controller(DW_RACE_DRY_RUN_FAIL="GET /instances?")
        self.assertNotEqual(0, result.returncode)
        self.assertIn("not creating new VMs", result.stderr)
        self.assertNotIn("POST", result.stderr)

    def test_every_ssh_and_scp_call_is_bounded_by_a_deadline(self):
        lines = CONTROLLER.read_text().splitlines()
        unbounded = [
            line for line in lines
            if re.search(r"(^|[;&|(]\s*|\s)(ssh|scp)\s", line)
            and not line.lstrip().startswith("#")
            and "timeout" not in line
            and "ssh-keygen" not in line
        ]
        self.assertEqual([], unbounded)

    def test_remote_bash_preserves_positional_arguments_after_ssh_joins_them(self):
        controller = CONTROLLER.read_text()
        helper = controller.split("\nremote_bash_until() {\n", 1)[1].split("\n}\n", 1)[0]
        script = "remote_bash_until() {\n" + helper + "\n}\n" + r"""
remote_until() {
    shift 2
    bash -c "$*"
}
remote_bash_until 60 driver "$@" <<'REMOTE'
printf '%s\0' "$@"
REMOTE
"""
        arguments = ["Temporal Compare", "workflow_dispatch", "46596384975", "1", "", "driver's label\nsecond line"]
        result = subprocess.run(["bash", "-c", script, "test", *arguments], capture_output=True, check=True, timeout=5)
        self.assertEqual(b"".join(argument.encode() + b"\0" for argument in arguments), result.stdout)

    def test_refuses_a_race_longer_than_the_lifetime_cap(self):
        result = self.run_controller(DW_RACE_WORKFLOWS="1000", DW_RACE_REPS="9")
        self.assertEqual(2, result.returncode)
        self.assertIn("exceeds DW_RACE_MAX_VM_MINUTES", result.stderr)

    def test_cleanup_lists_race_resources_only(self):
        result = self.run_controller("cleanup", DW_RACE_CLEANUP_RUN="42-1")
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertIn("DRY-RUN Vultr API: GET /instances?per_page=500", result.stderr)
        self.assertIn("DRY-RUN Vultr API: GET /vpcs?per_page=500", result.stderr)
        self.assertNotIn("POST", result.stderr)

    def test_post_race_cleanup_preserves_provisioning_log(self):
        with tempfile.TemporaryDirectory() as directory:
            options = {"DW_RACE_ARTIFACT_DIR": directory}
            result = self.run_controller(**options)
            self.assertEqual(0, result.returncode, result.stderr)
            log = Path(directory) / "provisioning.log"
            race_log = log.read_text()
            self.assertIn("Creating private VPC", race_log)

            result = self.run_controller("cleanup", DW_RACE_CLEANUP_RUN="42-1", **options)
            self.assertEqual(0, result.returncode, result.stderr)
            self.assertEqual(race_log, log.read_text())

            result = self.run_controller("cleanup", DW_RACE_CLEANUP_RUN="42-1",
                                         DW_RACE_DRY_RUN_FAIL="GET /instances?", **options)
            self.assertNotEqual(0, result.returncode, result.stderr)
            self.assertTrue(log.read_text().startswith(race_log))
            self.assertIn("Could not list Vultr instances and VPCs", log.read_text()[len(race_log):])

    def test_requires_an_api_key_outside_a_dry_run(self):
        result = self.run_controller(DW_RACE_DRY_RUN="0")
        self.assertNotEqual(0, result.returncode)
        self.assertIn("VULTR_API_KEY is required", result.stderr)


class WorkflowTest(unittest.TestCase):
    def test_dispatch_and_schedule_with_guards(self):
        text = WORKFLOW.read_text()
        on_block = text.split("\non:\n", 1)[1].split("\npermissions:", 1)[0]
        self.assertIn("  workflow_dispatch:", on_block)
        self.assertIn('cron: "43 22 * * 0"', on_block)
        # Server #1081: the Monday-to-Saturday nightly ended on 2026-12-15.
        self.assertEqual(1, on_block.count("cron:"))
        for trigger in ("pull_request", "pull_request_target", "push:", "workflow_run"):
            self.assertNotIn(trigger, on_block)
        self.assertIn("permissions:\n  contents: read\n", text)
        self.assertIn("concurrency:\n  group: temporal-compare\n  cancel-in-progress: false\n", text)
        plan, race = text.split("\n  race:\n", 1)
        self.assertIn("github.repository == 'durable-workflow/server' && github.ref == 'refs/heads/main'", plan)
        self.assertIn("github.event_name == 'schedule' && vars.DW_TEMPORAL_COMPARE_ENABLED != ''", plan)
        self.assertIn("vars.DW_TEMPORAL_COMPARE_ENABLED != 'false'", plan)
        self.assertNotIn("perf-soak", plan)
        self.assertNotIn("VULTR_PERF_API_KEY", plan)
        self.assertIn("needs: plan", race)
        self.assertIn("github.repository == 'durable-workflow/server' && github.ref == 'refs/heads/main'", race)
        self.assertIn("needs.plan.outputs.plans != '[]'", race)
        self.assertIn("max-parallel: 1", race)
        self.assertIn("environment: perf-soak", race)
        self.assertIn("secrets.VULTR_PERF_API_KEY", race)
        self.assertIn("format('temporal-compare-{0}', matrix.target_plan)", race)
        self.assertIn("retention-days: 90", race)

    def run_planner(
        self, event, schedule, history=None, requested_plan="vhp-1c-2gb-amd",
        *, opt_in="true", today="2026-12-01", jobs=None,
    ):
        text = WORKFLOW.read_text()
        plan = text.split("\n  race:\n", 1)[0]
        body = dedent(plan.split("\n        run: |\n", 1)[1])
        fixtures = """gh() {
          case "$6" in
            */actions/runs/*/jobs)
              local run_id="${6%/jobs}"
              jq -ce --arg id "${run_id##*/}" '.[$id]' <<< "$TEST_JOBS"
              ;;
            *)
              [[ $* == *'event=schedule'* && $* == *'status=success'* &&
                 $* == *'branch=main'* && $* == *"head_sha=$GITHUB_SHA"* ]] || return 2
              [[ -n $TEST_HISTORY ]] || return 3
              printf '%s\n' "$TEST_HISTORY"
              ;;
          esac
        }
        date() {
          if [[ $* == '-u +%F' ]]; then
            printf '%s\n' "$TEST_TODAY"
          else
            command date "$@"
          fi
        }
        """
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "output"
            summary = Path(directory) / "summary"
            result = subprocess.run(
                ["bash", "-c", fixtures + body],
                env={
                    **os.environ,
                    "EVENT": event,
                    "SCHEDULE": schedule,
                    "SCHEDULE_OPT_IN": opt_in,
                    "REQUESTED_PLAN": requested_plan,
                    "GITHUB_REPOSITORY": "durable-workflow/server",
                    "GITHUB_SHA": "candidate",
                    "GITHUB_RUN_ID": "42",
                    "GITHUB_OUTPUT": str(output),
                    "GITHUB_STEP_SUMMARY": str(summary),
                    "TEST_HISTORY": json.dumps(history) if history is not None else "",
                    "TEST_JOBS": json.dumps(jobs or {}),
                    "TEST_TODAY": today,
                },
                text=True,
                capture_output=True,
            )
            plans = json.loads(output.read_text().removeprefix("plans=")) if output.exists() else None
            return result, plans, summary.read_text() if summary.exists() else ""

    def test_manual_and_weekly_plans_do_not_read_run_history(self):
        result, plans, _ = self.run_planner("workflow_dispatch", "", opt_in="2026-11-30")
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertEqual(["vhp-1c-2gb-amd"], plans)
        result, plans, _ = self.run_planner("schedule", "43 22 * * 0")
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertEqual(["vhp-2c-4gb-amd", "vhp-1c-2gb-amd"], plans)

    def test_manual_requires_an_offered_plan(self):
        result, plans, _ = self.run_planner("workflow_dispatch", "", requested_plan="unknown")
        self.assertNotEqual(0, result.returncode)
        self.assertIsNone(plans)

    def test_scheduled_opt_in_stops_at_exclusive_utc_date(self):
        result, plans, summary = self.run_planner("schedule", "43 22 * * 0", opt_in="2026-12-01")
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertEqual([], plans)
        self.assertIn("ended at 2026-12-01 00:00 UTC", summary)

        result, plans, _ = self.run_planner("schedule", "43 22 * * 0", opt_in="2026-12-02")
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertEqual(["vhp-2c-4gb-amd", "vhp-1c-2gb-amd"], plans)

    def test_invalid_scheduled_opt_in_does_not_emit_plans(self):
        for opt_in in ("enabled", "2026-02-30"):
            result, plans, _ = self.run_planner("schedule", "43 22 * * 0", opt_in=opt_in)
            self.assertNotEqual(0, result.returncode)
            self.assertIsNone(plans)

    def test_invalid_schedule_or_unavailable_run_history_does_not_emit_plans(self):
        # The retired nightly cron is now an unexpected trigger too.
        for schedule, history in (
            ("unexpected", None),
            ("43 22 * * 1-6", None),
            ("43 22 * * 1-6", [{"workflow_runs": []}]),
        ):
            with self.subTest(schedule=schedule, history=history):
                result, plans, _ = self.run_planner("schedule", schedule, history)
                self.assertNotEqual(0, result.returncode)
                self.assertIsNone(plans)

    def test_job_timeout_outlasts_the_vm_lifetime_cap(self):
        text = WORKFLOW.read_text().split("\n  race:\n", 1)[1]
        timeout = int(text.split("timeout-minutes: ", 1)[1].split()[0])
        lifetime = int(text.split('DW_RACE_MAX_VM_MINUTES: "', 1)[1].split('"')[0])
        self.assertGreaterEqual(timeout - lifetime, 20)
        self.assertIn(f'DW_RACE_JOB_TIMEOUT_MINUTES: "{timeout}"', text)


if __name__ == "__main__":
    unittest.main()
