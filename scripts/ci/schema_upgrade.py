#!/usr/bin/env python3
"""Upgrades a database of the previous release to this build (Server #2140).

usage: schema_upgrade.py {sqlite|mysql|mariadb|pgsql}

It writes its report and the Servers' logs to `upgrade-evidence`.

The previous release starts on an empty database and starts six runs. One
completes, the others stay open: before their first task, on an activity, on a
timer, on a signal, and blocked because the worker couldn't replay it. Then

- on MySQL and MariaDB, which keep each change of a table, the start of this
  build is killed (SIGKILL) among the statements of the upgrade;
- this build starts and upgrades the database. With a database server, the
  previous release still runs then, as in a rolling update;
- the previous release refuses the upgraded database without changing it;
- a dump of the upgraded database restores into one that this build accepts;
- the open runs finish on this build, the blocked one without a repair, and each
  run has its summary.

Environment: SERVER_BIN, a Server executable, and NATIVE_RUST_IMAGE, the image
it runs in; DATABASE_IMAGE, the database server's image; SCHEMA_UPGRADE_SCOPE,
the prefix of the containers, volumes and network that the script creates and
removes at the end.
"""
import base64
import io
import json
import os
import pathlib
import re
import secrets
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request

REGISTRY = "ghcr.io/durable-workflow/server"
PREVIOUS = "3.76.0"
PREVIOUS_IMAGE = f"{REGISTRY}@sha256:4a7932369462bc6dadf3c3abc1775adda274ad9586e6b401c8ffbffaea41c7a3"
DATABASES = {
    "mysql": "mirror.gcr.io/library/mysql:8.0",
    "mariadb": "mirror.gcr.io/library/mariadb:10.11",
    "pgsql": "mirror.gcr.io/library/postgres:17",
}
OUT = pathlib.Path("upgrade-evidence")
SCOPE = os.environ.get("SCHEMA_UPGRADE_SCOPE", "dw-schema-upgrade")
PASSWORD = secrets.token_hex(16)
TOKEN = secrets.token_hex(16)
KEY = "base64:" + base64.b64encode(secrets.token_bytes(32)).decode()
# An empty list and null in the Avro codec.
EMPTY = {"codec": "avro", "blob": "wwHioz3/VYAiNwwA"}
NULL = {"codec": "avro", "blob": "wwHioz3/VYAiNwA="}
FILE = "/app/database/database.sqlite"
INDEXES = "SELECT COUNT(DISTINCT TABLE_NAME,INDEX_NAME) FROM information_schema.STATISTICS WHERE TABLE_SCHEMA=DATABASE()"


def run(*command, check=True, **options):
    done = subprocess.run(command, capture_output=True, **options)
    if check and done.returncode != 0:
        sys.exit(f"{' '.join(command[:12])} … exited {done.returncode}\n{done.stdout[-3000:]!r}\n{done.stderr[-3000:].decode(errors='replace')}")
    return done


def docker(*arguments, **options):
    return run("docker", *arguments, **options)


def until(what, probe, seconds=90):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        found = probe()
        if found:
            return found
        time.sleep(0.2)
    sys.exit(f"timed out: {what}")


class Database:
    """One database server, or a volume with a SQLite file."""

    def __init__(self, kind):
        self.kind, self.name, self.container = kind, "durable_workflow", f"{SCOPE}-db"
        if kind == "sqlite":
            return
        environment = {"MYSQL_ROOT_PASSWORD": PASSWORD, "MYSQL_DATABASE": "first", "MARIADB_ROOT_PASSWORD": PASSWORD,
                       "MARIADB_DATABASE": "first", "POSTGRES_PASSWORD": PASSWORD}
        flags = [f"-e{name}={value}" for name, value in environment.items()]
        data = "/var/lib/postgresql" if kind == "pgsql" else "/var/lib/mysql"
        docker("run", "-d", "--name", self.container, "--network", SCOPE, "--network-alias", "db", "--memory=4g",
               "--tmpfs", f"{data}:rw,size=2g", *flags, DATABASE)
        until("the database server starts", lambda: self.sql("SELECT 1", database=None, check=False).returncode == 0)

    def volume(self, name=None):
        return ["-v", f"{SCOPE}-{name or self.name}:/app/database"]

    def client(self, database):
        if self.kind == "pgsql":
            return ["psql", "-h127.0.0.1", "-Upostgres", "-AtqX", "-vON_ERROR_STOP=1", database or "postgres"]
        client = "mariadb" if self.kind == "mariadb" else "mysql"
        return [client, "-h127.0.0.1", "-uroot", "--batch", "--skip-column-names", "--binary-mode", *([database] if database else [])]

    def inside(self, *command, stdin=None, check=True):
        return docker("exec", "-i", "-e", f"PGPASSWORD={PASSWORD}", "-e", f"MYSQL_PWD={PASSWORD}", self.container, *command,
                      input=stdin, check=check)

    def sql(self, sql, database="", check=True):
        return self.inside(*self.client(self.name if database == "" else database), stdin=sql.encode(), check=check)

    def sqlite(self, sql):
        """The rows of the query, and the file with everything from its log."""
        # A running Server can write while its files are copied. Then copy again.
        for attempt in range(5):
            copied = docker("run", "--rm", *self.volume(), "--entrypoint=tar", PREVIOUS_IMAGE, "-C", "/app/database", "-c", ".",
                            check=attempt == 4)
            if copied.returncode == 0:
                break
        files = copied.stdout
        with tempfile.TemporaryDirectory() as copy, tarfile.open(fileobj=io.BytesIO(files)) as archive:
            archive.extractall(copy, filter="data")
            file = pathlib.Path(copy) / pathlib.Path(FILE).name
            connection = sqlite3.connect(file)
            try:
                rows = [[str(value) for value in row] for row in connection.execute(sql)]
                connection.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchall()
            finally:
                connection.close()
            return rows, file.read_bytes()

    def rows(self, sql):
        if self.kind == "sqlite":
            return self.sqlite(sql)[0]
        return [re.split(r"[|\t]", line) for line in self.sql(sql).stdout.decode().splitlines()]

    def create(self, name):
        self.name = name
        if self.kind == "sqlite":
            docker("volume", "rm", "-f", f"{SCOPE}-{name}")
            # The volume takes the owner of the image's directory.
            docker("volume", "create", f"{SCOPE}-{name}")
            docker("run", "--rm", *self.volume(), "--entrypoint=true", PREVIOUS_IMAGE)
        elif self.kind == "pgsql":
            self.sql(f"DROP DATABASE IF EXISTS {name}", database=None)
            self.sql(f"CREATE DATABASE {name}", database=None)
        else:
            self.sql(f"DROP DATABASE IF EXISTS {name}; CREATE DATABASE {name} CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;"
                     f"CREATE USER IF NOT EXISTS owner IDENTIFIED BY '{PASSWORD}'; GRANT ALL ON {name}.* TO owner", database=None)

    def dump(self):
        if self.kind == "sqlite":
            return self.sqlite("SELECT 1")[1]
        if self.kind == "pgsql":
            text = self.inside("pg_dump", "-h127.0.0.1", "-Upostgres", self.name).stdout
            # pg_dump writes a random \\restrict key into each dump.
            return b"\n".join(line for line in text.split(b"\n") if not line.startswith((b"\\restrict", b"\\unrestrict")))
        tool = ["mariadb-dump"] if self.kind == "mariadb" else ["mysqldump", "--set-gtid-purged=OFF"]
        return self.inside(*tool, "-h127.0.0.1", "-uroot", "--single-transaction", "--quick", "--hex-blob", "--no-tablespaces",
                           "--routines", "--skip-dump-date", self.name).stdout

    def restore(self, name, dump):
        self.create(name)
        if self.kind == "sqlite":
            docker("run", "--rm", "-i", *self.volume(), "--entrypoint=sh", PREVIOUS_IMAGE, "-c", f"cat > {FILE}", input=dump)
        else:
            self.inside(*self.client(name), stdin=dump)

    def flags(self, name=None):
        name = name or self.name
        if self.kind == "sqlite":
            return [*self.volume(name), "-eDB_CONNECTION=sqlite", f"-eDB_DATABASE={FILE}"]
        port, user = (5432, "postgres") if self.kind == "pgsql" else (3306, "owner")
        return [f"-eDB_CONNECTION={'pgsql' if self.kind == 'pgsql' else 'mysql'}", "-eDB_HOST=db", f"-eDB_PORT={port}",
                f"-eDB_DATABASE={name}", f"-eDB_USERNAME={user}", f"-eDB_PASSWORD={PASSWORD}"]


class Release:
    """A Server: the previous release, or this build."""

    def __init__(self, version):
        self.version = version
        self.container = f"{SCOPE}-{'previous' if version == PREVIOUS else 'server'}"
        self.flags = ["-eDW_AUTH_DRIVER=token", f"-eDW_AUTH_TOKEN={TOKEN}", f"-eDW_SERVER_KEY={KEY}", "-eDW_RUST_EXPERIMENTAL=1"]
        self.image = PREVIOUS_IMAGE
        if version != PREVIOUS:
            binary = os.path.realpath(os.environ["SERVER_BIN"])
            self.image = os.environ["NATIVE_RUST_IMAGE"]
            self.flags += ["-v", f"{binary}:/usr/local/bin/server-under-test:ro", "--user=1000:1000", "-eDW_BIND_ADDRESS=0.0.0.0:8080", "-eDW_RUST_MAINTENANCE_LOOP=1",
                           "--entrypoint=/usr/local/bin/server-under-test"]

    def command(self, database, *command, name=None, check=True):
        return docker("run", "--rm", "--network", SCOPE, *database.flags(name), *self.flags, self.image, *command, check=check)

    def start(self, database):
        docker("run", "-d", "--name", self.container, "--network", SCOPE, "-p", "127.0.0.1:0:8080",
               *database.flags(), *self.flags, self.image)
        port = docker("port", self.container, "8080/tcp").stdout.decode().split(":")[-1].strip()
        api = Api(f"http://127.0.0.1:{port}")
        until(f"{self.version} is ready", lambda: self.alive() and api.ready())
        return api

    def alive(self):
        if docker("inspect", "--format={{.State.Running}}", self.container).stdout.strip() == b"true":
            return True
        sys.exit(f"{self.version} stopped:\n" + docker("logs", self.container).stderr.decode())

    def stop(self):
        docker("stop", "-t20", self.container, check=False)
        logs = docker("logs", self.container, check=False)
        with open(OUT / "server.log", "ab") as log:
            log.write(f"\n== {self.version}\n".encode() + logs.stdout + logs.stderr)
        docker("rm", "-fv", self.container, check=False)

    def refuses(self, database, reason, *command):
        """The Server, or the command, stops with the reason and changes nothing."""
        before = database.dump()
        done = self.command(database, *command, check=False)
        output = (done.stdout + done.stderr).decode()
        if done.returncode == 0 or reason not in output:
            sys.exit(f"{self.version} {command}: expected {reason}, exit {done.returncode}\n{output[-3000:]}")
        if database.dump() != before:
            sys.exit(f"{self.version} {command} changed the database that it refused")
        return output


class Api:
    def __init__(self, url):
        self.url = url

    def ready(self):
        try:
            return self.call("GET", "/api/ready")[0] == 200
        except OSError:
            return False

    def call(self, method, path, body=None):
        headers = {"Authorization": f"Bearer {TOKEN}", "X-Namespace": "default", "Accept": "application/json",
                   "Content-Type": "application/json", "X-Durable-Workflow-Control-Plane-Version": "2",
                   "X-Durable-Workflow-Protocol-Version": "1.20"}
        request = urllib.request.Request(self.url + path, None if body is None else json.dumps(body).encode(), headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=60) as answer:
                return answer.status, json.loads(answer.read() or b"null")
        except urllib.error.HTTPError as error:
            return error.code, json.loads(error.read() or b"null")

    def ok(self, *request):
        status, body = self.call(*request)
        if status >= 300:
            sys.exit(f"{request[:2]}: {status} {str(body)[:600]}")
        return body

    def register(self):
        manifest = {name: {"supported": name == "worker_sessions", "minimum_protocol_version": "1.18"}
                    for name in ("local_activities", "worker_sessions", "sticky_execution")}
        self.lease = {"lease_owner": "worker"}
        answer = self.ok("POST", "/api/worker/register", {
            "worker_id": "worker", "task_queue": "upgrade", "runtime": "php", "supported_workflow_types": ["sample"],
            "supported_activity_types": ["step"], "capabilities": ["worker_sessions"], "capability_manifest": manifest,
            "workflow_command_contracts": {"sample": {"signals": ["go"], "signal_contracts": [{"name": "go", "parameters": []}],
                                                      "updates": [], "update_validators": [], "update_contracts": []}}})
        self.lease["registration_token"] = answer["registration_token"]

    def poll(self, kind):
        return self.ok("POST", f"/api/worker/{kind}-tasks/poll", {"worker_id": "worker", "task_queue": "upgrade", "timeout_seconds": 1})["task"]

    def finish(self, task, commands):
        self.ok("POST", f"/api/worker/workflow-tasks/{task['task_id']}/complete", {
            **self.lease, "workflow_task_attempt": task["workflow_task_attempt"], "commands": commands})

    def block(self, task):
        self.ok("POST", f"/api/worker/workflow-tasks/{task['task_id']}/fail", {
            **self.lease, "workflow_task_attempt": task["workflow_task_attempt"],
            "failure": {"type": "NonDeterministicReplayError", "message": "the workflow's code is another one",
                        "reason": "condition_wait_key_mismatch", "sequence": 1}})

    def status(self, workflow):
        return self.ok("GET", f"/api/workflows/{workflow}")["status"]


DONE = [{"type": "complete_workflow", "result": NULL}]
STEPS = {
    "completed": DONE,
    "activity": [{"type": "schedule_activity", "activity_type": "step", "arguments": EMPTY, "worker_session": {"session_id": "held"}}],
    "timer": [{"type": "start_timer", "delay_seconds": 5}],
    "signal": [{"type": "open_signal_wait", "signal_name": "go"}],
    "blocked": None,
}


def seed(api):
    api.register()
    for workflow, commands in STEPS.items():
        api.ok("POST", "/api/workflows", {"workflow_id": workflow, "workflow_type": "sample", "task_queue": "upgrade", "input": EMPTY})
        task = until(f"the task of {workflow}", lambda: api.poll("workflow"))
        if commands:
            api.finish(task, commands)
        else:
            api.block(task)
    api.ok("POST", "/api/workflows", {"workflow_id": "untouched", "workflow_type": "sample", "task_queue": "upgrade", "input": EMPTY})
    # A worker that stops closes its session, and 3.76.0 never gave it to another
    # one. The activity that waits for it has to run after the upgrade (#2196).
    session = {"worker_id": "worker", "session_id": "held", "registration_token": api.lease["registration_token"]}
    api.ok("POST", "/api/worker/sessions", session)
    api.ok("DELETE", "/api/worker/sessions/held", {**session, "reason": "worker_shutdown"})


def finish(api):
    api.register()
    api.ok("POST", "/api/workflows/signal/signal/go", {"input": EMPTY})

    def finished():
        # The blocked run may be tried a minute later, and a worker that sends
        # no heartbeat for so long gets no more tasks.
        api.ok("POST", "/api/worker/heartbeat", {**api.lease, "worker_id": "worker"})
        activity = api.poll("activity")
        if activity:
            api.ok("POST", f"/api/worker/activity-tasks/{activity['task_id']}/complete", {
                **api.lease, "activity_attempt_id": activity["activity_attempt_id"], "result": NULL})
        task = api.poll("workflow")
        if task:
            api.finish(task, DONE)
        open_runs.clear()
        open_runs.update({workflow: answer for workflow in [*STEPS, "untouched"]
                          if (answer := api.ok("GET", f"/api/workflows/{workflow}"))["status"] != "completed"})
        return not open_runs
    open_runs = {}
    try:
        until("every run completes", finished, 120)
    except SystemExit:
        print(json.dumps(open_runs, indent=1), file=sys.stderr)
        raise


def kill_upgrade(database, build):
    """Kills a start while its upgrade waits for a table that somebody reads."""
    before = int(database.rows(INDEXES)[0][0])
    reader = subprocess.Popen(["docker", "exec", "-e", f"MYSQL_PWD={PASSWORD}", database.container, *database.client(database.name),
                               "-e", "BEGIN; SELECT COUNT(*) FROM workflow_runs; DO SLEEP(4)"], stdout=subprocess.DEVNULL)
    time.sleep(0.5)
    name = f"{SCOPE}-killed"
    docker("run", "-d", "--name", name, "--network", SCOPE, *database.flags(), *build.flags, build.image)
    waiting = "SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE STATE LIKE 'Waiting for table metadata lock%' AND INFO LIKE 'ALTER TABLE workflow_runs %'"
    until("the upgrade waits among its statements", lambda: database.rows(waiting) == [["1"]], 4)
    docker("kill", "--signal=KILL", name)
    code = docker("inspect", "--format={{.State.ExitCode}}", name).stdout.strip()
    docker("rm", "-f", name)
    reader.wait()
    marker = database.rows("SELECT engine FROM dw_server_schema")
    left = int(database.rows(INDEXES)[0][0])
    if code != b"137" or marker != [["rust-upgrading"]] or not 0 < before - left < 43:
        sys.exit(f"the kill didn't interrupt the upgrade: exit {code}, marker {marker}, {before} indexes before, {left} left")
    return left


def upgrade(database):
    previous, build = Release(PREVIOUS), Release("this build")
    database.create("durable_workflow")
    old = previous.start(database)
    seed(old)
    report = {"database": database.kind, "previous": PREVIOUS}
    if database.kind == "sqlite":
        previous.stop()
    if database.kind in ("mysql", "mariadb"):
        report["indexes_left_at_the_kill"] = kill_upgrade(database, build)
    started = time.monotonic()
    api = build.start(database)
    report["ready_after_seconds"] = round(time.monotonic() - started, 1)
    log = docker("logs", build.container).stderr.decode()
    if "has upgraded the database" not in log:
        sys.exit(f"the log doesn't say that the database was upgraded: {log}")
    if database.kind != "sqlite":
        until(f"{PREVIOUS} gets no more traffic", lambda: not old.ready())
    previous.stop()
    build.stop()
    previous.refuses(database, "native_schema_newer_than_binary")
    # A dump of the upgraded database restores into one that is accepted.
    if database.kind != "sqlite":
        database.restore("restored", database.dump())
        database.name = "durable_workflow"
        build.command(database, "schema-check", name="restored")
    api = build.start(database)
    summaries = database.rows("SELECT COUNT(*) FROM workflow_runs r JOIN workflow_run_summaries s ON s.id=r.id")
    if summaries != [["6"]]:
        sys.exit(f"summaries for {summaries} of 6 runs")
    finish(api)
    build.stop()
    return report


def clean():
    for name in ("server", "previous", "killed", "db"):
        docker("rm", "-fv", f"{SCOPE}-{name}", check=False)
    for name in ("durable_workflow", "restored"):
        docker("volume", "rm", "-f", f"{SCOPE}-{name}", check=False)
    docker("network", "rm", SCOPE, check=False)


if __name__ == "__main__":
    kind = sys.argv[1]
    DATABASE = os.environ.get("DATABASE_IMAGE") or DATABASES.get(kind, "")
    OUT.mkdir(parents=True, exist_ok=True)
    clean()
    pull = pathlib.Path(__file__).with_name("pull-images.sh")
    run("bash", str(pull), os.environ["NATIVE_RUST_IMAGE"], DATABASE, PREVIOUS_IMAGE)
    try:
        docker("network", "create", SCOPE)
        report = json.dumps(upgrade(Database(kind)))
        print(report)
        (OUT / "report.json").write_text(report + "\n", encoding="utf-8")
    except SystemExit:
        Release(PREVIOUS).stop()
        Release("this build").stop()
        raise
    finally:
        clean()
