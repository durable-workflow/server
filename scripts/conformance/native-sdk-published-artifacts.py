"""Drive a published native Server through published SDK packages.

Runs inside the probe image that native-sdk-published-artifacts.sh builds from
Packagist, PyPI and the CLI's GitHub release. Every product call goes through
an installed client: the PHP SDK through native-sdk-php.php, the Python SDK in
process, and the `dw` CLI binary. Raw HTTP is used only for catalog setup,
credential setup, history reads and the malformed-request cells, which no
client lets an application send. Waterline is read through its own session
and cookie-authenticated API, as its UI reads it.

Usage: python3 native-sdk-published-artifacts.py {signals-queries|nexus|migration-seed|migration-verify}

The result goes to $DW_NATIVE_RESULT_DIR/<scope>-result.json. The process
exits 1 when any check fails.
"""
import asyncio
import datetime
import importlib.metadata
import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

from durable_workflow import Client

HERE = os.path.dirname(os.path.abspath(__file__))
URL = os.environ["DW_NATIVE_SERVER_URL"]
TOKEN = os.getenv("DW_NATIVE_AUTH_TOKEN", "dev-token")
RESULT_DIR = os.environ.get("DW_NATIVE_RESULT_DIR", "/result")
COUNTER = "conformance.native.counter"
CALLER = "conformance.native.nexus-caller"
PHP = ["php", os.path.join(HERE, "native-sdk-php.php")]
PYTHON = [sys.executable, os.path.join(HERE, "native-sdk-python.py")]
CLI = os.getenv("DW_NATIVE_CLI", "dw")
CLI_RELEASE = "/opt/dw-cli/release.json"
VIEWER_TOKEN = os.getenv("DW_NATIVE_VIEWER_TOKEN", "")
WATERLINE_PATH = os.getenv("DW_NATIVE_WATERLINE_PATH", "/waterline")
# What the Waterline session reports about the Server that serves it.
WATERLINE_SERVED = {}


class Run:
    def __init__(self, scope):
        self.scope = scope
        self.checks = []
        self.observations = {}
        self.started_at = now()

    def check(self, name, passed, observed=None):
        self.checks.append({"check": name, "status": "pass" if passed else "fail", "observed": observed})
        print(("PASS " if passed else "FAIL ") + name + ("" if passed else " " + json.dumps(observed)[:2000]),
              flush=True)
        return passed

    def write(self, extra=None):
        failed = [item["check"] for item in self.checks if item["status"] != "pass"]
        record = {
            "schema": "durable-workflow.server.native-sdk-published-artifacts.result",
            "version": 1,
            "scope": self.scope,
            "started_at": self.started_at,
            "finished_at": now(),
            "outcome": "pass" if self.checks and not failed else "fail",
            "failed_checks": failed,
            "artifacts": artifacts(),
            "checks": self.checks,
            "observations": self.observations,
            **(extra or {}),
        }
        os.makedirs(RESULT_DIR, exist_ok=True)
        with open(os.path.join(RESULT_DIR, f"{self.scope}-result.json"), "w", encoding="utf8") as output:
            json.dump(record, output, indent=2, sort_keys=True, default=str)
        return record["outcome"] == "pass"


def now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat()


def artifacts():
    try:
        with open("/opt/php/vendor/composer/installed.json", encoding="utf8") as installed:
            php_version = next(package["version"] for package in json.load(installed)["packages"]
                               if package["name"] == "durable-workflow/sdk")
    except (OSError, ValueError, KeyError, StopIteration):
        php_version = None
    try:
        with open(CLI_RELEASE, encoding="utf8") as release:
            cli = json.load(release)
        reported = subprocess.run([CLI, "--version"], capture_output=True, text=True, timeout=30, check=False,
                                  env=cli_environment()).stdout.strip()
        cli["reported_version"] = reported
    except (OSError, ValueError, subprocess.SubprocessError):
        cli = None
    return {
        "server_version": os.getenv("DW_SERVER_VERSION"),
        "server_image": os.getenv("DW_SERVER_IMAGE"),
        "php_sdk": {"package": "durable-workflow/sdk", "version": php_version, "channel": "packagist"},
        "python_sdk": {"package": "durable-workflow", "version": importlib.metadata.version("durable-workflow"),
                       "channel": "pypi"},
        "cli": cli,
        # Waterline is the UI the native image serves (DW_WATERLINE_ENABLED);
        # the standalone durableworkflow/waterline image is deprecated.
        "waterline": {"distribution": "built into the native Server image", "image": os.getenv("DW_SERVER_IMAGE"),
                      "base_path": WATERLINE_PATH, **WATERLINE_SERVED},
    }


def http(method, path, body=None, namespace="default", raw=None):
    data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
    request = urllib.request.Request(URL + path, method=method, data=data, headers={
        "Authorization": "Bearer " + TOKEN, "X-Namespace": namespace, "Accept": "application/json",
        "X-Durable-Workflow-Control-Plane-Version": "2", "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            text = response.read()
            return response.status, json.loads(text) if text else None
    except urllib.error.HTTPError as error:
        text = error.read()
        try:
            return error.code, json.loads(text) if text else None
        except ValueError:
            return error.code, text.decode(errors="replace")[:500]


def history_events(workflow_id, run_id, namespace="default"):
    status, body = http("GET", f"/api/workflows/{workflow_id}/runs/{run_id}/history", namespace=namespace)
    if status != 200 or not isinstance(body, dict):
        return status, []
    return status, [event.get("event_type") for event in body.get("events", [])]


def history_view(workflow_id, run_id, namespace="default"):
    """Every history event of a run as [sequence, event_type], through every page."""
    events, token = [], None
    for _ in range(50):
        query = "?page_size=500" + (f"&next_page_token={urllib.parse.quote(token)}" if token else "")
        status, body = http("GET", f"/api/workflows/{workflow_id}/runs/{run_id}/history{query}", namespace=namespace)
        if status != 200 or not isinstance(body, dict):
            return None
        events += [[event.get("sequence"), event.get("event_type")] for event in body.get("events", [])]
        token = body.get("next_page_token")
        if not token:
            return events
    return None


def cli_environment():
    home = os.path.join(os.environ.get("TMPDIR", "/tmp"), "dw-cli-home")
    os.makedirs(home, exist_ok=True)
    return {"PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"), "HOME": home,
            "DURABLE_WORKFLOW_SERVER_URL": URL, "DURABLE_WORKFLOW_AUTH_TOKEN": TOKEN}


def cli(*args, namespace="default"):
    """Run the published `dw` binary with JSON output: its exit code and document."""
    completed = subprocess.run([CLI, *args, f"--namespace={namespace}", "--output=json", "--no-interaction"],
                               capture_output=True, text=True, timeout=120, env=cli_environment(), check=False)
    try:
        document = json.loads(completed.stdout) if completed.stdout.strip() else None
    except ValueError:
        document = completed.stdout[-2000:]
    view = {"exit_code": completed.returncode, "document": document}
    if completed.returncode != 0 and completed.stderr.strip():
        view["stderr"] = completed.stderr[-1000:]
    return view


async def cli_client(request, namespace="default"):
    """The CLI, answering as the SDK client fixtures do."""
    action = request["action"]
    workflow_id = request["workflow_id"]
    if action == "signal":
        args = ["workflow:signal", workflow_id, request["signal"], "--input=" + json.dumps(request.get("arguments", []))]
    elif action == "query":
        args = ["workflow:query", workflow_id, request["query"], "--input=" + json.dumps(request.get("arguments", []))]
    else:
        raise ValueError("unknown CLI action " + action)
    if request.get("run_id"):
        args.append("--run-id=" + request["run_id"])
    answer = await asyncio.to_thread(cli, *args, namespace=namespace)
    document = answer["document"] if isinstance(answer["document"], dict) else {}
    if answer["exit_code"] != 0:
        return {"ok": False, "error_class": "dw", "exit_code": answer["exit_code"],
                "status": document.get("status_code"), "reason": document.get("reason"),
                "message": str(document.get("error") or answer.get("stderr") or "")[:1000]}
    view = {"ok": True}
    if action == "query":
        view["value"] = document.get("result")
    return view


def cli_history(workflow_id, run_id, namespace="default"):
    answer = cli("workflow:history", workflow_id, run_id, namespace=namespace)
    document = answer["document"]
    if answer["exit_code"] != 0 or not isinstance(document, dict):
        return None, answer
    return [[event.get("sequence"), event.get("event_type")] for event in document.get("events", [])], answer


def cli_describe(workflow_id, run_id, namespace="default"):
    answer = cli("workflow:describe", workflow_id, "--run-id=" + run_id, namespace=namespace)
    document = answer["document"] if isinstance(answer["document"], dict) else {}
    return {"exit_code": answer["exit_code"], "workflow_id": document.get("workflow_id"),
            "run_id": document.get("run_id"), "status": document.get("status"),
            "workflow_type": document.get("workflow_type")}


def check_cli_run(run, label, workflow_id, run_id, status, namespace="default"):
    """`dw workflow:describe` and `workflow:history` agree with the Server's own history."""
    described = cli_describe(workflow_id, run_id, namespace)
    run.check(f"{label}: dw workflow:describe reads the {status} run",
              described["exit_code"] == 0 and described["workflow_id"] == workflow_id
              and described["run_id"] == run_id and described["status"] == status, described)
    listed, answer = cli_history(workflow_id, run_id, namespace)
    expected = history_view(workflow_id, run_id, namespace)
    run.check(f"{label}: dw workflow:history lists the run's history in order",
              listed is not None and listed == expected and len(listed) > 0,
              {"cli": listed, "server": expected, "answer": None if listed is not None else answer})
    return described, listed


def cli_refusal(observation, status, reason):
    """The CLI's typed error envelope: a non-zero exit with the Server's status and reason."""
    return (not observation.get("ok") and observation.get("exit_code") not in (None, 0)
            and observation.get("status") == status and observation.get("reason") == reason)


class Waterline:
    """One Waterline sign-in, read the way the UI reads: the session cookie on
    `{base}/api/*`, and the session's CSRF token on every POST."""

    def __init__(self, token, namespace="default", access=None):
        body = {"token": token, "namespace": namespace}
        if access:
            body["access"] = access
        request = urllib.request.Request(URL + WATERLINE_PATH + "/session", method="POST",
                                         data=json.dumps(body).encode(),
                                         headers={"Content-Type": "application/json", "Accept": "application/json"})
        self.cookie = None
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                self.status = response.status
                self.document = json.loads(response.read())
                cookie = response.headers.get("Set-Cookie", "")
                self.cookie = cookie.split(";", 1)[0] if "=" in cookie else None
        except urllib.error.HTTPError as error:
            self.status = error.code
            self.document = {"reason": "sign_in_refused", "body": error.read().decode(errors="replace")[:500]}
        self.csrf = self.document.get("csrf_token")
        if self.document.get("server"):
            WATERLINE_SERVED["served_server"] = self.document["server"]

    def view(self):
        """The session document without its CSRF token."""
        return {key: value for key, value in self.document.items() if key != "csrf_token"}

    def request(self, method, path, body=None):
        headers = {"Accept": "application/json", "X-Durable-Workflow-Control-Plane-Version": "2"}
        if self.cookie:
            headers["Cookie"] = self.cookie
        data = None
        if method != "GET":
            headers["X-DW-CSRF-Token"] = self.csrf or ""
            headers["Content-Type"] = "application/json"
            data = json.dumps(body if body is not None else {}).encode()
        request = urllib.request.Request(URL + WATERLINE_PATH + "/api" + path, method=method, data=data,
                                         headers=headers)
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                text = response.read()
                return response.status, json.loads(text) if text else None
        except urllib.error.HTTPError as error:
            text = error.read()
            try:
                return error.code, json.loads(text) if text else None
            except ValueError:
                return error.code, text.decode(errors="replace")[:500]

    def find(self, workflow_id):
        """The workflow's row in the run list, paging as the list page does."""
        token = None
        for _ in range(40):
            query = "?page_size=200" + (f"&next_page_token={urllib.parse.quote(token)}" if token else "")
            status, body = self.request("GET", "/workflows" + query)
            if status != 200 or not isinstance(body, dict):
                return {"status": status, "body": body}
            for row in body.get("workflows", []):
                if row.get("workflow_id") == workflow_id:
                    return row
            token = body.get("next_page_token")
            if not token:
                return None
        return None

    def run_detail(self, workflow_id, run_id):
        return self.request("GET", f"/workflows/{urllib.parse.quote(workflow_id, safe='')}/runs/"
                                   f"{urllib.parse.quote(run_id, safe='')}/observation?history_page_size=50")

    def history(self, workflow_id, run_id):
        events, token = [], None
        for _ in range(50):
            query = "?page_size=1000" + (f"&next_page_token={urllib.parse.quote(token)}" if token else "")
            status, body = self.request("GET", f"/workflows/{urllib.parse.quote(workflow_id, safe='')}/runs/"
                                               f"{urllib.parse.quote(run_id, safe='')}/history{query}")
            if status != 200 or not isinstance(body, dict):
                return None
            events += body.get("events", [])
            token = body.get("next_page_token")
            if not token:
                return events
        return None


def operator_credential(namespace):
    """An operator runtime credential bound to one namespace, issued with the admin token."""
    token = "operator-" + uuid.uuid4().hex + uuid.uuid4().hex
    status, body = http("PUT", f"/api/runtime-credentials/conformance-operator-{namespace}-{uuid.uuid4().hex[:8]}",
                        {"token": token, "subject": f"conformance:operator:{namespace}", "roles": ["operator"],
                         "tenant": namespace})
    return (token if status in (200, 201) else None), {"status": status, "roles": (body or {}).get("roles")
                                                         if isinstance(body, dict) else body}


# Session capabilities that only a writing role may hold. A viewer session
# must not report any of them, so the UI shows none of their controls.
OPERATOR_CAPABILITIES = ("write_workflows", "manage_schedules", "pause_activity_dispatch")


def waterline_sessions(run, namespace="default"):
    """Sign in to Waterline as an operator and as a viewer, and check what each may do."""
    token, issued = operator_credential(namespace)
    run.check(f"waterline {namespace}: an operator runtime credential is issued", token is not None, issued)
    operator = Waterline(token or "missing", namespace)
    caps = operator.document.get("capabilities") or {}
    run.check(f"waterline {namespace}: the operator signs in and may act on workflows",
              operator.status == 201 and operator.cookie and operator.document.get("principal", {}).get("roles")
              == ["operator"] and all(caps.get(name) is True for name in OPERATOR_CAPABILITIES)
              and caps.get("admin") is False, operator.view())
    viewer = Waterline(VIEWER_TOKEN, namespace)
    caps = viewer.document.get("capabilities") or {}
    run.check(f"waterline {namespace}: a viewer session reads and queries but holds no operator capability",
              viewer.status == 201 and viewer.cookie and viewer.document.get("principal", {}).get("roles") == ["viewer"]
              and caps.get("read_workflows") is True and caps.get("query") is True
              and not any(caps.get(name) for name in OPERATOR_CAPABILITIES) and caps.get("admin") is False,
              viewer.view())
    run.observations[f"waterline-{namespace}-sessions"] = {"operator": operator.view(), "viewer": viewer.view()}
    return operator, viewer


def check_waterline_run(run, label, waterline, workflow_id, run_id, status, signals=None, query=None, viewer=None,
                        namespace="default"):
    """The run as Waterline's list and run detail show it, against the Server's own history."""
    row = waterline.find(workflow_id)
    run.check(f"{label}: Waterline's run list shows the run as {status}",
              isinstance(row, dict) and row.get("run_id") == run_id and row.get("status") == status, row)
    code, detail = waterline.run_detail(workflow_id, run_id)
    expected = history_view(workflow_id, run_id, namespace) or []
    detail = detail if isinstance(detail, dict) else {}
    run.check(f"{label}: Waterline's run detail shows status {status} and {len(expected)} history events",
              code == 200 and detail.get("run_id") == run_id and detail.get("status") == status
              and detail.get("history_event_count") == len(expected),
              {"http": code, "status": detail.get("status"), "history_event_count": detail.get("history_event_count"),
               "server_history_events": len(expected)})
    events = waterline.history(workflow_id, run_id) or []
    run.check(f"{label}: Waterline's history matches the Server's",
              [[event.get("sequence"), event.get("event_type")] for event in events] == expected,
              {"waterline": len(events), "server": len(expected)})
    if signals is not None:
        received = [event for event in events if event.get("event_type") == "SignalReceived"]
        names = [(event.get("payload") or {}).get("signal_name") for event in received]
        run.check(f"{label}: Waterline shows the run's {len(signals)} signal rows in order",
                  names == signals, {"expected": signals, "waterline": names})
        contract = detail.get("command_contract") or {}
        run.check(f"{label}: Waterline's run detail lists the declared signals and queries",
                  {"increment", "set", "finish"} <= set(contract.get("signals") or [])
                  and "current" in (contract.get("queries") or []), contract)
    if query is not None:
        reader = viewer or waterline
        code, answer = reader.request("POST", f"/workflows/{urllib.parse.quote(workflow_id, safe='')}/runs/"
                                              f"{urllib.parse.quote(run_id, safe='')}/query/current", {"input": []})
        value = answer.get("result") if isinstance(answer, dict) else None
        run.check(f"{label}: a Waterline {'viewer' if viewer else 'operator'} query returns the run's state",
                  code == 200 and value == query, {"http": code, "result": value, "expected": query})
    return detail


def check_viewer_refused(run, label, viewer, workflow_id, run_id, namespace="default"):
    """A viewer session cannot signal through Waterline, and the attempt changes nothing."""
    before = history_view(workflow_id, run_id, namespace)
    code, answer = viewer.request("POST", f"/workflows/{urllib.parse.quote(workflow_id, safe='')}/runs/"
                                          f"{urllib.parse.quote(run_id, safe='')}/signal/increment",
                                  {"input": [1, "viewer"], "request_id": "viewer-" + uuid.uuid4().hex})
    after = history_view(workflow_id, run_id, namespace)
    run.check(f"{label}: a Waterline viewer's signal is refused as forbidden and leaves no history",
              code == 403 and isinstance(answer, dict) and answer.get("reason") == "forbidden" and before == after,
              {"http": code, "answer": answer, "history_unchanged": before == after})


def php_client(request, namespace=None):
    env = dict(os.environ)
    if namespace:
        env["DW_NATIVE_NAMESPACE"] = namespace
    completed = subprocess.run(PHP + ["client"], input=json.dumps(request), capture_output=True, text=True,
                               timeout=120, env=env, check=False)
    lines = [line for line in completed.stdout.splitlines() if line.startswith("{")]
    if completed.returncode != 0 or not lines:
        return {"ok": False, "error_class": "fixture", "message": (completed.stderr or completed.stdout)[-2000:]}
    return json.loads(lines[-1])


def failure(error):
    view = {"ok": False, "error_class": type(error).__name__, "message": str(error)[:1000]}
    for field in ("status", "reason"):
        value = getattr(error, field, None)
        if callable(value):
            value = value()
        if isinstance(value, (str, int)):
            view[field] = value
    return view


class PythonClient:
    """The published Python SDK client, answering as the PHP fixture does."""

    def __init__(self, api):
        self.api = api

    async def __call__(self, request):
        try:
            return await self.handle(request)
        except Exception as error:  # noqa: BLE001 - every SDK failure is an observation
            return failure(error)

    async def handle(self, request):
        action = request["action"]
        if action == "start":
            handle = await self.api.start_workflow(workflow_type=request.get("workflow_type", COUNTER),
                                                   workflow_id=request["workflow_id"],
                                                   task_queue=request["task_queue"], input=request.get("input", []))
            return {"ok": True, "workflow_id": handle.workflow_id, "run_id": handle.run_id}
        if action == "service-execute":
            result = await self.api.execute_nexus_operation(
                request["endpoint"], request["service"], request["operation"], request.get("arguments", []),
                mode=request.get("mode"), wait_for=request.get("wait_for"),
                idempotency_key=request.get("idempotency_key"), raise_on_failure=False)
            return {"ok": True, "service_call_id": result.service_call_id, "status": result.status,
                    "accepted": result.accepted, "reason": result.reason, "outcome": result.outcome}
        handle = self.api.get_workflow_handle(request["workflow_id"], run_id=request.get("run_id"))
        if action == "signal":
            await handle.signal(request["signal"], request.get("arguments", []))
            return {"ok": True}
        if action == "query":
            answer = await handle.query(request["query"], request.get("arguments", []))
            # The Python SDK returns the query response document; its value is "result".
            if isinstance(answer, dict) and "query_name" in answer and "result" in answer:
                answer = answer["result"]
            return {"ok": True, "value": answer}
        if action == "result":
            return {"ok": True, "value": await handle.result(timeout=request.get("timeout", 30))}
        if action == "describe":
            return {"ok": True, "status": (await handle.describe()).status}
        raise ValueError("unknown action " + action)


class Workers:
    """SDK worker processes that the probe can SIGKILL and replace."""

    def __init__(self, prefix="worker"):
        self.processes = {}
        self.generation = 0
        self.prefix = prefix

    def start(self, runtime, queue, namespace="default"):
        self.generation += 1
        worker_id = f"{runtime}-{queue}-{self.generation}"
        command = (PHP if runtime == "sdk-php" else PYTHON) + ["worker", queue, worker_id]
        log = open(os.path.join(RESULT_DIR, f"{self.prefix}-{worker_id}.log"), "w", encoding="utf8")
        env = dict(os.environ, DW_NATIVE_NAMESPACE=namespace)
        process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=log, text=True, env=env)
        line = process.stdout.readline()
        if '"registered"' not in line:
            raise RuntimeError(f"{runtime} worker did not start: {line!r}")
        self.processes[(runtime, queue)] = process
        return {"worker_id": worker_id, "pid": process.pid, "registration": json.loads(line)}

    def kill(self, runtime, queue):
        process = self.processes.pop((runtime, queue))
        process.kill()
        process.wait()
        return process.returncode

    def stop_all(self):
        for process in self.processes.values():
            process.terminate()
        for process in self.processes.values():
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill()
        self.processes.clear()


async def until(probe, accept, deadline=120.0):
    """Call probe until accept(observation) holds or the deadline passes."""
    end = time.monotonic() + deadline
    while True:
        observation = await probe()
        if accept(observation) or time.monotonic() > end:
            return observation
        await asyncio.sleep(0.5)


def expected_state(increments, sets, runtime):
    count = sets[-1] if sets else 0
    count += sum(by for by, _ in increments)
    return {"count": count, "increments": [list(item) for item in increments], "sets": list(sets), "runtime": runtime}


def refused(observation, *statuses):
    return not observation.get("ok") and (not statuses or observation.get("status") in statuses)


async def signals_queries(run):
    """Signals and queries across PHP/Python workers, PHP/Python clients and the CLI."""
    workers = Workers()
    operator, viewer = waterline_sessions(run)
    async with Client(URL, token=TOKEN, namespace="default") as api:
        python = PythonClient(api)

        async def php(request):
            return await asyncio.to_thread(php_client, request)

        clients = {"sdk-php": php, "sdk-python": python}
        # The order each cell's signals are sent in, from three clients; the
        # `set` lands between increments. `client` and `other` are the two SDKs.
        ordered = [("client", "increment", (2, "a")), ("other", "increment", (3, "b")),
                   ("dw", "increment", (4, "cli")), ("client", "set", (10,)), ("other", "increment", (1, "c"))]
        before = [arguments for _, signal, arguments in ordered if signal == "increment"]
        try:
            for runtime in ("sdk-php", "sdk-python"):
                queue = f"native-sq-{runtime}-{uuid.uuid4().hex[:6]}"
                run.observations[f"{runtime}-worker"] = workers.start(runtime, queue)
                cells = {}
                for name, client in clients.items():
                    other = clients["sdk-python" if name == "sdk-php" else "sdk-php"]
                    senders = {"client": client, "other": other, "dw": cli_client}
                    workflow_id = f"native-sq-{runtime}-{name}-{uuid.uuid4().hex[:8]}"
                    started = await client({"action": "start", "workflow_id": workflow_id, "task_queue": queue})
                    cell = f"{runtime}-worker/{name}-client"
                    if not run.check(f"{cell}: start", started.get("ok") and started.get("run_id"), started):
                        continue
                    run_id = started["run_id"]
                    # Ordered delivery from three clients, each acknowledged before the next.
                    acks = [await senders[sender]({"action": "signal", "workflow_id": workflow_id, "signal": signal,
                                                   "arguments": list(arguments)})
                            for sender, signal, arguments in ordered]
                    run.check(f"{cell}: five signals from both SDK clients and dw workflow:signal acknowledged",
                              all(a.get("ok") for a in acks), acks)
                    expected = expected_state(before, [10], runtime)
                    for observer_name, observer in ((name, client), ("cross", other), ("dw", cli_client)):
                        observed = await until(lambda o=observer: o({"action": "query", "workflow_id": workflow_id,
                                                                     "query": "current"}),
                                               lambda value: value.get("value") == expected)
                        run.check(f"{cell}: {observer_name} query sees the ordered signals",
                                  observed.get("value") == expected, {"expected": expected, "observed": observed})
                    cells[name] = {"workflow_id": workflow_id, "run_id": run_id, "client": client, "other": other}

                # Worker loss: signals accepted with no worker, then a cold replacement.
                run.observations[f"{runtime}-killed-exit"] = workers.kill(runtime, queue)
                for name, cell in cells.items():
                    ack = await cell["client"]({"action": "signal", "workflow_id": cell["workflow_id"],
                                                "signal": "increment", "arguments": [5, "d"]})
                    run.check(f"{runtime}-worker/{name}-client: signal accepted while no worker runs", ack.get("ok"),
                              ack)
                run.observations[f"{runtime}-replacement"] = workers.start(runtime, queue)
                for name, cell in cells.items():
                    label = f"{runtime}-worker/{name}-client"
                    increments = before + [(5, "d")]
                    expected = expected_state(increments, [10], runtime)
                    observed = await until(lambda c=cell: c["other"]({"action": "query", "workflow_id": c["workflow_id"],
                                                                     "query": "current"}),
                                           lambda value: value.get("value") == expected)
                    run.check(f"{label}: replacement worker replays history and answers the query",
                              observed.get("value") == expected, {"expected": expected, "observed": observed})
                    # Unknown and malformed requests through the SDKs and the CLI.
                    for client_name, client in (("own", cell["client"]), ("cross", cell["other"])):
                        unknown_signal = await client({"action": "signal", "workflow_id": cell["workflow_id"],
                                                       "signal": "not-declared", "arguments": []})
                        run.check(f"{label}: {client_name} client's undeclared signal is refused",
                                  refused(unknown_signal, 404, 409, 422), unknown_signal)
                        malformed = await client({"action": "signal", "workflow_id": cell["workflow_id"],
                                                  "signal": "increment", "arguments": ["five", 5]})
                        run.check(f"{label}: {client_name} client's mistyped signal arguments are refused",
                                  refused(malformed, 422), malformed)
                        unknown_query = await client({"action": "query", "workflow_id": cell["workflow_id"],
                                                      "query": "not-declared"})
                        run.check(f"{label}: {client_name} client's undeclared query is refused",
                                  refused(unknown_query), unknown_query)
                    status, raw_refusal = http("POST", f"/api/workflows/{cell['workflow_id']}/signal/not-declared",
                                               {"input": [], "request_id": "raw-" + uuid.uuid4().hex})
                    undeclared = await cli_client({"action": "signal", "workflow_id": cell["workflow_id"],
                                                   "signal": "not-declared", "arguments": []})
                    run.check(f"{label}: dw workflow:signal reports the undeclared signal's typed refusal",
                              cli_refusal(undeclared, status, (raw_refusal or {}).get("reason")),
                              {"dw": undeclared, "server": {"status": status, "reason": (raw_refusal or {}).get("reason")}})
                    status, body = http("POST", f"/api/workflows/{cell['workflow_id']}/signal/increment",
                                        raw=b'{"input": ')
                    run.check(f"{label}: an unparseable signal body is refused", status in (400, 422),
                              {"status": status, "body": body})
                    _, events = history_events(cell["workflow_id"], cell["run_id"])
                    run.check(f"{label}: refused signals leave no history",
                              events.count("SignalReceived") == len(ordered) + 1, events)
                    check_cli_run(run, f"{label} open run", cell["workflow_id"], cell["run_id"], "waiting")
                    check_waterline_run(run, f"{label} open run", operator, cell["workflow_id"], cell["run_id"],
                                        "waiting", query=expected, viewer=viewer)
                    check_viewer_refused(run, f"{label} open run", viewer, cell["workflow_id"], cell["run_id"])
                    # Completion, then signals and queries against the closed run.
                    finished = await cell["client"]({"action": "signal", "workflow_id": cell["workflow_id"],
                                                     "signal": "finish", "arguments": []})
                    result = await cell["other"]({"action": "result", "workflow_id": cell["workflow_id"], "timeout": 45})
                    run.check(f"{label}: finish completes the original run with the full state",
                              finished.get("ok") and result.get("value") == expected,
                              {"finish": finished, "result": result, "expected": expected})
                    late = await cell["client"]({"action": "signal", "workflow_id": cell["workflow_id"],
                                                 "signal": "increment", "arguments": [1, "late"]})
                    run.check(f"{label}: a signal to the completed run is refused", refused(late, 409), late)
                    status, raw_late = http("POST", f"/api/workflows/{cell['workflow_id']}/signal/increment",
                                            {"input": [1, "late"], "request_id": "raw-" + uuid.uuid4().hex})
                    cli_late = await cli_client({"action": "signal", "workflow_id": cell["workflow_id"],
                                                 "signal": "increment", "arguments": [1, "late"]})
                    run.check(f"{label}: dw workflow:signal reports the late signal's typed refusal",
                              status == 409 and cli_refusal(cli_late, status, (raw_late or {}).get("reason")),
                              {"dw": cli_late, "server": {"status": status, "reason": (raw_late or {}).get("reason")}})
                    for client_name, client in (("own", cell["client"]), ("cross", cell["other"]), ("dw", cli_client)):
                        closed = await client({"action": "query", "workflow_id": cell["workflow_id"], "query": "current"})
                        run.observations[f"{label}-{client_name}-completed-query"] = closed
                        run.check(f"{label}: {client_name} query on the completed run returns its final state",
                                  closed.get("value") == expected, {"expected": expected, "observed": closed})
                    _, events = history_events(cell["workflow_id"], cell["run_id"])
                    run.check(f"{label}: history keeps one completion and seven received signals",
                              events.count("WorkflowCompleted") == 1
                              and events.count("SignalReceived") == len(ordered) + 2, events)
                    check_cli_run(run, f"{label} completed run", cell["workflow_id"], cell["run_id"], "completed")
                    signals = [signal for _, signal, _ in ordered] + ["increment", "finish"]
                    check_waterline_run(run, f"{label} completed run", operator, cell["workflow_id"], cell["run_id"],
                                        "completed", signals=signals, query=expected, viewer=viewer)
        finally:
            workers.stop_all()


def service_call_view(document):
    """The fields every client shows for a service call, wherever they sit in its document."""
    call = document.get("service_call") if isinstance(document.get("service_call"), dict) else document
    call = call.get("data") if isinstance(call.get("data"), dict) else call
    return {"service_call_id": call.get("service_call_id") or call.get("id"), "status": call.get("status"),
            "outcome": call.get("outcome")}


NEXUS_OPERATIONS = {
    # Native dispatches activity_execution and invocable_http handlers.
    "create": {"handler_binding_kind": "activity_execution", "handler_target_reference": "billing.invoice",
               "handler_binding": {"activity_type": "billing.invoice", "queue": "billing"},
               "deadline_policy": {"timeout_seconds": 300}},
    "expire": {"handler_binding_kind": "activity_execution", "handler_target_reference": "billing.invoice",
               "handler_binding": {"activity_type": "billing.invoice", "queue": "billing"},
               "deadline_policy": {"timeout_seconds": 1}},
    # A workflow-bound handler: refused before Server #1746's second slice,
    # run since.
    "start-invoice": {"handler_binding_kind": "start_workflow", "handler_target_reference": "billing.invoice",
                      "handler_binding": {"workflow_type": "billing.invoice", "queue": "billing"}},
}
# The authored callers' service: one activity_execution operation for each
# service runtime, run by that runtime's worker in `billing` (Server #1746).
SERVICE = "conformance.native.invoice"
RUNTIMES = ("sdk-php", "sdk-python")
for _runtime in RUNTIMES:
    NEXUS_OPERATIONS[f"invoice-{_runtime}"] = {
        "handler_binding_kind": "activity_execution", "handler_target_reference": SERVICE,
        "handler_binding": {"activity_type": SERVICE, "task_queue": f"native-nexus-service-{_runtime}"},
        "deadline_policy": {"timeout_seconds": 300}}


async def nexus(run):
    """Published SDK Nexus callers against the native service-call surface."""
    for namespace in ("billing", "orders"):
        status, body = http("POST", "/api/namespaces", {"name": namespace, "retention_days": 1})
        run.check(f"namespace {namespace} created", status == 201, {"status": status, "body": body})
    setup = [http("POST", "/api/service-endpoints", {"endpoint_name": "billing"}, "billing"),
             http("POST", "/api/service-endpoints/billing/services", {"service_name": "invoices"}, "billing")]
    for operation, binding in NEXUS_OPERATIONS.items():
        setup.append(http("POST", "/api/service-endpoints/billing/services/invoices/operations",
                          {"operation_name": operation, "operation_mode": "sync", **binding}, "billing"))
    run.check("service catalog registered", all(status == 201 for status, _ in setup), setup)

    async def php(request, namespace="billing"):
        return await asyncio.to_thread(php_client, request, namespace)

    target = {"endpoint": "billing", "service": "invoices"}
    async with Client(URL, token=TOKEN, namespace="billing") as billing, \
            Client(URL, token=TOKEN, namespace="orders") as orders:
        python = PythonClient(billing)
        catalog = await php({"action": "catalog"})
        run.check("PHP SDK reads the endpoint and operations from the catalog",
                  "billing" in (catalog.get("endpoints") or [])
                  and set(NEXUS_OPERATIONS) <= set(catalog.get("operations") or []), catalog)

        # An admitted call, then the same idempotency key from the other SDK.
        key = "native-nexus-" + uuid.uuid4().hex
        started = await php({"action": "service-start", "operation": "create", "arguments": [{"order": "o-1"}],
                             "idempotency_key": key, **target})
        call_id = started.get("service_call_id")
        run.check("PHP SDK starts an admitted service call", started.get("ok") and call_id
                  and started.get("status") == "accepted", started)
        replay = await python({"action": "service-execute", "operation": "create", "arguments": [{"order": "o-1"}],
                               "mode": "async", "wait_for": "accepted", "idempotency_key": key, **target})
        run.check("Python SDK replays the PHP call from its idempotency key", replay.get("ok")
                  and replay.get("service_call_id") == call_id and replay.get("accepted") is True, replay)

        # A Python-admitted call, described and cancelled through the PHP SDK.
        admitted = await python({"action": "service-execute", "operation": "create", "arguments": [{"order": "o-2"}],
                                 "mode": "async", "wait_for": "accepted", **target})
        other_id = admitted.get("service_call_id")
        run.check("Python SDK admits a service call", admitted.get("ok") and admitted.get("accepted") is True
                  and other_id and other_id != call_id, admitted)
        described = await php({"action": "service-describe", "operation": "create", "service_call_id": other_id,
                               **target})
        run.check("PHP SDK describes the Python-admitted call", described.get("service_call_id") == other_id
                  and described.get("status") == "accepted", described)
        cancelled = await php({"action": "service-cancel", "operation": "create", "service_call_id": other_id,
                               "reason": "conformance", **target})
        again = await php({"action": "service-describe", "operation": "create", "service_call_id": other_id, **target})
        run.check("PHP SDK cancels the call and the cancellation is durable",
                  cancelled.get("status") == "cancelled" and again.get("status") == "cancelled",
                  {"cancel": cancelled, "describe": again})
        untouched = await php({"action": "service-describe", "operation": "create", "service_call_id": call_id,
                               **target})
        run.check("cancelling one call leaves the other admitted", untouched.get("status") == "accepted", untouched)

        # A call past its operation deadline.
        expiring = await php({"action": "service-start", "operation": "expire", **target})
        await asyncio.sleep(2.5)
        expired = await php({"action": "service-describe", "operation": "expire",
                             "service_call_id": expiring.get("service_call_id"), **target})
        run.check("a call past its operation deadline fails as timed_out", expiring.get("ok")
                  and expired.get("status") == "failed" and expired.get("outcome") == "timed_out",
                  {"start": expiring, "describe": expired})

        # The CLI and Waterline describe the admitted, cancelled and
        # timed-out calls as the SDK clients did.
        calls = {"admitted": ("create", call_id, untouched), "cancelled": ("create", other_id, again),
                 "timed-out": ("expire", expiring.get("service_call_id"), expired)}
        operator, viewer = waterline_sessions(run, "billing")
        for label, (operation, service_call_id, sdk_view) in calls.items():
            sdk_view = {"service_call_id": sdk_view.get("service_call_id"), "status": sdk_view.get("status"),
                        "outcome": sdk_view.get("outcome")}
            answer = await asyncio.to_thread(cli, "service-call:describe", "billing", "invoices", operation,
                                             service_call_id or "missing", namespace="billing")
            document = answer["document"] if isinstance(answer["document"], dict) else {}
            seen = service_call_view(document)
            run.observations[f"dw-service-call-{label}"] = seen
            run.check(f"{label} call: dw service-call:describe matches the SDK clients' view",
                      answer["exit_code"] == 0 and seen["service_call_id"] == service_call_id
                      and seen["status"] == sdk_view.get("status") and seen["outcome"] == sdk_view.get("outcome"),
                      {"dw": seen, "exit_code": answer["exit_code"], "sdk": sdk_view})
            call_path = "/service-catalog/calls/" + urllib.parse.quote(service_call_id or "missing", safe="")
            for role, session in (("operator", operator), ("viewer", viewer)):
                code, row = session.request("GET", call_path)
                shown = service_call_view(row if isinstance(row, dict) else {})
                run.check(f"{label} call: Waterline's {role} service-call row matches the SDK clients' view",
                          code == 200 and shown["service_call_id"] == service_call_id
                          and shown["status"] == sdk_view.get("status") and shown["outcome"] == sdk_view.get("outcome"),
                          {"http": code, "waterline": shown, "sdk": sdk_view})
        code, page = operator.request("GET", "/service-catalog/calls?page=1&per_page=25")
        listed = {row.get("service_call_id") or row.get("id") for row in (page or {}).get("data", [])} \
            if isinstance(page, dict) else set()
        run.check("Waterline's service-call list shows all three calls",
                  code == 200 and {item[1] for item in calls.values()} <= listed,
                  {"http": code, "listed": sorted(item for item in listed if item)})

        # Workflow-bound handler kinds: an image before Server #1746's second
        # slice refuses them explicitly; a later one starts the bound run.
        for name, caller in (("PHP", php), ("Python", python)):
            bound = await caller({"action": "service-execute", "operation": "start-invoice",
                                  "arguments": [{"order": "o-3"}], **target})
            run.observations[f"{name}-workflow-bound"] = bound
            refusal = not bound.get("accepted") and (bound.get("status") == 501
                                                     or bound.get("reason") == "rust_capability_not_implemented")
            started = bound.get("accepted") is True and bound.get("status") == "started"
            run.check(f"{name} SDK sees native refuse or start a workflow-bound handler", refusal or started, bound)

        # Authored caller workflows (Server #1746). A Server that lists
        # start_service_operation in its worker protocol runs them, which is
        # checked for every caller and service pair; an earlier one is
        # checked for its explicit refusal.
        if server_runs_service_operations():
            await authored_execution(run, orders)
        else:
            await authored_refusals(run, orders)


def server_runs_service_operations():
    status, info = http("GET", "/api/cluster/info")
    capabilities = ((info or {}).get("worker_protocol") or {}).get("server_capabilities") if isinstance(info, dict) else None
    commands = (capabilities or {}).get("supported_workflow_task_commands") if isinstance(capabilities, dict) else None
    return status == 200 and isinstance(commands, list) and "start_service_operation" in commands


def caller_call_rows(workflow_id):
    """The caller-indexed service calls of a workflow in `orders`."""
    status, body = http("GET", f"/api/workflows/{urllib.parse.quote(workflow_id, safe='')}/nexus-operations",
                        namespace="orders")
    return body.get("nexus_operations", []) if status == 200 and isinstance(body, dict) else []


def service_call_events(workflow_id, run_id):
    """A caller run's ServiceCall* events, each [event_type, payload]."""
    status, body = http("GET", f"/api/workflows/{workflow_id}/runs/{run_id}/history", namespace="orders")
    if status != 200 or not isinstance(body, dict):
        return []
    return [[event.get("event_type"), event.get("payload") or {}] for event in body.get("events", [])
            if str(event.get("event_type")).startswith(("ServiceCall", "ServiceOperation"))]


def service_invocations(service_runtime, order):
    """The service activity's invocations for an order, from its workers' logs."""
    prefix = f"nexus-{service_runtime}-native-nexus-service-{service_runtime}"
    count = 0
    for name in sorted(os.listdir(RESULT_DIR)):
        if not name.startswith(prefix):
            continue
        with open(os.path.join(RESULT_DIR, name), encoding="utf8", errors="replace") as log:
            for line in log:
                if '"service-invoked"' in line and order in line:
                    count += 1
    return count


async def authored_execution(run, orders):
    """Every PHP/Python caller and service pair, each across a cold replay of its caller."""
    status, info = http("GET", "/api/cluster/info")
    info = info if isinstance(info, dict) else {}
    contract = info.get("nexus_contract") if isinstance(info.get("nexus_contract"), dict) else {}
    runner = contract.get("host_runner_contract") if isinstance(contract.get("host_runner_contract"), dict) else {}
    server = (info.get("worker_protocol") or {}).get("server_capabilities") or {}
    run.check("cluster info advertises Nexus: capabilities.nexus, nexus_contract and the cooperative cancellation",
              status == 200 and (info.get("capabilities") or {}).get("nexus") is True
              and contract.get("schema") == "durable-workflow.v2.nexus.contract" and contract.get("version") == 2
              and runner.get("runner_path") == "scripts/conformance/native-sdk-published-artifacts.sh"
              and server.get("nexus_cooperative_cancellation") is True
              and server.get("nexus_cooperative_cancellation_binding_kinds") == ["workflow_run"],
              {"http": status, "nexus": (info.get("capabilities") or {}).get("nexus"), "schema": contract.get("schema"),
               "runner": runner.get("runner_path"),
               "nexus_cooperative_cancellation": server.get("nexus_cooperative_cancellation"),
               "binding_kinds": server.get("nexus_cooperative_cancellation_binding_kinds")})
    client = PythonClient(orders)
    workers = Workers(prefix="nexus")
    try:
        for caller_runtime in RUNTIMES:
            for service_runtime in RUNTIMES:
                await authored_pair(run, client, workers, caller_runtime, service_runtime)
    finally:
        workers.stop_all()


async def authored_pair(run, client, workers, caller_runtime, service_runtime):
    """One authored call from a caller workflow to a service in another
    namespace. The caller's worker is killed once the call is admitted, the
    service runs it, and a fresh worker replays the caller from scratch."""
    label = f"{caller_runtime} caller -> {service_runtime} service"
    tag = uuid.uuid4().hex[:8]
    order = f"o-{caller_runtime}-{service_runtime}-{tag}"
    caller_queue = f"native-nexus-caller-{caller_runtime}-{tag}"
    service_queue = f"native-nexus-service-{service_runtime}"
    workflow_id = f"native-nexus-pair-{caller_runtime}-{service_runtime}-{tag}"
    evidence = {"caller_runtime": caller_runtime, "service_runtime": service_runtime, "order": order,
                "workflow_id": workflow_id, "operation": f"invoice-{service_runtime}"}
    run.observations[f"authored-{caller_runtime}-{service_runtime}"] = evidence
    evidence["first_caller_worker"] = workers.start(caller_runtime, caller_queue, namespace="orders")
    started = await client({"action": "start", "workflow_type": CALLER, "workflow_id": workflow_id,
                            "task_queue": caller_queue, "input": [order, f"invoice-{service_runtime}"]})
    evidence["start"] = started
    run_id = started.get("run_id")
    # No service worker runs yet, so the admitted call stays open and the
    # caller waits on it.
    admitted = await until(lambda: asyncio.to_thread(service_call_events, workflow_id, run_id),
                           lambda events: any(kind == "ServiceCallStarted" for kind, _ in events), 60)
    evidence["admitted_events"] = [kind for kind, _ in admitted]
    evidence["call_issued_at"] = now()
    workers.kill(caller_runtime, caller_queue)
    evidence["caller_worker_stopped_at"] = now()
    run.check(f"{label}: the authored call is admitted as ServiceCallStarted",
              started.get("ok") and [kind for kind, _ in admitted] == ["ServiceCallStarted"], evidence)

    # The service runs the call in `billing` while the caller has no worker.
    evidence["service_worker"] = workers.start(service_runtime, service_queue, namespace="billing")
    rows = await until(lambda: asyncio.to_thread(caller_call_rows, workflow_id),
                       lambda rows: len(rows) == 1 and rows[0].get("status") == "completed", 90)
    evidence["call_completed_at"] = now()
    evidence["caller_history_rows"] = rows

    # A fresh caller worker replays the run from its history and finishes it.
    evidence["caller_worker_restarted_at"] = now()
    evidence["second_caller_worker"] = workers.start(caller_runtime, caller_queue, namespace="orders")
    result = await client({"action": "result", "workflow_id": workflow_id, "run_id": run_id, "timeout": 90})
    evidence["result"] = result
    workers.kill(caller_runtime, caller_queue)
    workers.kill(service_runtime, service_queue)
    events = service_call_events(workflow_id, run_id)
    rows = caller_call_rows(workflow_id)
    invocations = service_invocations(service_runtime, order)
    evidence.update({"events": events, "caller_history_rows": rows, "service_invocation_count": invocations})
    call_ids = {payload.get("service_call_id") for _, payload in events}
    sequences = {payload.get("sequence") for _, payload in events}
    rendered = json.dumps(result.get("value"), sort_keys=True, default=str)
    run.check(f"{label}: the caller completes with the service's result after a cold replay",
              result.get("ok") is True and order in rendered and service_runtime in rendered,
              {"result": result})
    run.check(f"{label}: the caller's history holds one ServiceCallStarted and one ServiceCallCompleted for one call",
              [kind for kind, _ in events] == ["ServiceCallStarted", "ServiceCallCompleted"]
              and len(call_ids) == 1 and None not in call_ids and len(sequences) == 1,
              {"events": [[kind, payload.get("sequence"), payload.get("service_call_id")] for kind, payload in events]})
    run.check(f"{label}: the caller history route lists the one completed call",
              len(rows) == 1 and rows[0].get("service_call_id") in call_ids and rows[0].get("status") == "completed"
              and rows[0].get("target_namespace") == "billing",
              rows)
    run.check(f"{label}: the service ran the call exactly once", invocations == 1, {"service_invocation_count": invocations})


async def authored_refusals(run, orders):
    """An image that does not advertise start_service_operation.

    Python SDK 2.46.0 and later refuse in workflow code and fail the run with
    ServiceOperationsUnavailable (sdk-python#518); earlier ones send the
    command. An image before Server #1746's third slice refuses it; a later
    one admits the caller's activity_execution call, whose activity no worker
    here runs, so the caller waits.
    """
    python_refuses = version_at_least(importlib.metadata.version("durable-workflow"), (2, 46, 0))
    failures = {}
    admitted = {}
    workers = Workers()
    try:
        for runtime in RUNTIMES:
            queue = f"native-nexus-{runtime}-{uuid.uuid4().hex[:6]}"
            workers.start(runtime, queue, namespace="orders")
            workflow_id = f"native-nexus-caller-{runtime}-{uuid.uuid4().hex[:8]}"
            started = await PythonClient(orders)({"action": "start", "workflow_type": CALLER,
                                                  "workflow_id": workflow_id, "task_queue": queue,
                                                  "input": ["o-4"]})
            await asyncio.sleep(6)
            _, events = history_events(workflow_id, started.get("run_id"), namespace="orders")
            described = await PythonClient(orders)({"action": "describe", "workflow_id": workflow_id})
            failures[runtime] = workflow_failure(workflow_id, started.get("run_id"), "orders")
            run.observations[f"{runtime}-authored-caller"] = {"start": started, "events": events,
                                                              "describe": described,
                                                              "failure": failures[runtime]}
            fails_run = runtime == "sdk-python" and python_refuses
            sends = runtime == "sdk-python" and not python_refuses
            admitted[runtime] = any(str(e) == "ServiceCallStarted" for e in events)
            called = any(str(e).startswith("ServiceCall") for e in events)
            run.check(f"{runtime} authored caller: native admits no service call from workflow code"
                      + (", or admits its activity call" if sends else ""),
                      started.get("ok") and (not called or (sends and admitted[runtime]))
                      and (described.get("status") == "failed" if fails_run
                           else described.get("status") not in ("completed", "failed")),
                      {"events": events, "describe": described})
    finally:
        workers.stop_all()
    # The PHP SDK refuses locally because the image does not advertise
    # start_service_operation. An earlier Python SDK sends it: an image
    # before Server #1746 refuses the command, a later one refused the
    # caller's activity_execution operation until its third slice, and
    # one since admits it.
    for runtime, markers in (("sdk-php", ("service_operations_unavailable",)),
                             ("sdk-python", None if python_refuses
                              else ("unsupported_workflow_command", "rust_capability_not_implemented"))):
        if markers is None:
            run.check(f"{runtime} authored caller: the run fails with ServiceOperationsUnavailable",
                      "ServiceOperationsUnavailable" in json.dumps(failures.get(runtime)), failures.get(runtime))
            continue
        if admitted.get(runtime):
            continue
        path = [name for name in os.listdir(RESULT_DIR) if name.startswith(f"worker-{runtime}-native-nexus")]
        text = "".join(open(os.path.join(RESULT_DIR, name), encoding="utf8").read() for name in path)
        run.check(f"{runtime} authored caller: the worker reports {' or '.join(markers)}",
                  any(marker in text for marker in markers), text[-1500:])


def check_cli_migrated(run, name, original, source_release):
    """`dw workflow:describe` and `workflow:history` on a run the source server wrote."""
    workflow_id, run_id = original["workflow_id"], original["run_id"]
    described = cli_describe(workflow_id, run_id)
    status, current = http("GET", f"/api/workflows/{workflow_id}/runs/{run_id}")
    current_status = current.get("status") if status == 200 and isinstance(current, dict) else None
    expected_status = "completed" if name == "completed" else current_status
    run.check(f"{name}: dw workflow:describe reads the run migrated from {source_release}",
              described["exit_code"] == 0 and described["workflow_id"] == workflow_id and described["run_id"] == run_id
              and described["status"] == expected_status == current_status,
              {"dw": described, "server_status": current_status, "source_status": original.get("status")})
    listed, answer = cli_history(workflow_id, run_id)
    recorded = original.get("history") or []
    if name == "completed":
        unchanged = listed == recorded
        claim = "the history the source server recorded, unchanged"
    else:
        unchanged = listed is not None and listed[:len(recorded)] == recorded
        claim = "the history the source server recorded as its prefix"
    run.check(f"{name}: dw workflow:history reads {claim}", bool(recorded) and unchanged,
              {"source": recorded, "dw": listed, "answer": None if listed is not None else answer})


def version_at_least(version, minimum):
    try:
        return tuple(int(part) for part in version.split(".")[:3]) >= minimum
    except ValueError:
        return False


def workflow_failure(workflow_id, run_id, namespace):
    """The WorkflowFailed event's payload, if the run failed."""
    status, body = http("GET", f"/api/workflows/{workflow_id}/runs/{run_id}/history", namespace=namespace)
    if status != 200 or not isinstance(body, dict):
        return None
    for event in body.get("events", []):
        if event.get("event_type") == "WorkflowFailed":
            return event.get("payload")
    return None


# The longest a carried run may wait after the upgraded server is ready before
# a worker claims it again (Server #1749).
POLLS_RESUME_SECONDS = 30
MIGRATION_QUEUES = {"sdk-python": "migration-python", "sdk-php": "migration-php"}
# Runs left waiting before the upgrade: name, worker runtime, starting client,
# signals applied before the upgrade, and the signal accepted with no worker.
MIGRATION_PLAN = [("waiting-python", "sdk-python", "sdk-php", [(2, "a")], (4, "c")),
                  ("waiting-php", "sdk-php", "sdk-python", [(3, "b")], (5, "d"))]


def migration_clients(api):
    python = PythonClient(api)

    async def php(request):
        return await asyncio.to_thread(php_client, request)

    return {"sdk-php": php, "sdk-python": python}


def other_client(name):
    return "sdk-python" if name == "sdk-php" else "sdk-php"


async def migration_seed(run, leg, source_release):
    """In-flight and completed runs written through the SDKs before the upgrade."""
    workers = Workers(run.scope)
    seed = {"leg": leg, "source_release": source_release, "runs": {}}
    async with Client(URL, token=TOKEN, namespace="default") as api:
        clients = migration_clients(api)
        try:
            for runtime, queue in MIGRATION_QUEUES.items():
                run.observations[f"{runtime}-worker"] = workers.start(runtime, queue)
            for name, runtime, starter, before, _ in MIGRATION_PLAN:
                workflow_id = f"{leg}-{name}-{uuid.uuid4().hex[:8]}"
                started = await clients[starter]({"action": "start", "workflow_id": workflow_id,
                                                  "task_queue": MIGRATION_QUEUES[runtime]})
                for by, label in before:
                    await clients[other_client(starter)]({"action": "signal", "workflow_id": workflow_id,
                                                          "signal": "increment", "arguments": [by, label]})
                expected = expected_state(before, [], runtime)
                observed = await until(lambda w=workflow_id, s=starter: clients[s](
                    {"action": "query", "workflow_id": w, "query": "current"}),
                    lambda value: value.get("value") == expected)
                run.check(f"{name}: started on {source_release} and its signal applied",
                          started.get("ok") and observed.get("value") == expected,
                          {"start": started, "query": observed})
                seed["runs"][name] = {"workflow_id": workflow_id, "run_id": started.get("run_id"), "runtime": runtime}
            completed_id = f"{leg}-completed-{uuid.uuid4().hex[:8]}"
            started = await clients["sdk-php"]({"action": "start", "workflow_id": completed_id,
                                                "task_queue": MIGRATION_QUEUES["sdk-python"]})
            await clients["sdk-python"]({"action": "signal", "workflow_id": completed_id, "signal": "set",
                                         "arguments": [7]})
            # Finish only once the first signal is applied.
            applied = expected_state([], [7], "sdk-python")
            await until(lambda: clients["sdk-php"]({"action": "query", "workflow_id": completed_id,
                                                    "query": "current"}),
                        lambda value: value.get("value") == applied)
            await clients["sdk-php"]({"action": "signal", "workflow_id": completed_id, "signal": "finish",
                                      "arguments": []})
            result = await clients["sdk-python"]({"action": "result", "workflow_id": completed_id, "timeout": 60})
            run.check(f"completed: a run completes on {source_release}",
                      result.get("value") == expected_state([], [7], "sdk-python"), result)
            seed["runs"]["completed"] = {"workflow_id": completed_id, "run_id": started.get("run_id"),
                                         "result": result.get("value")}
        finally:
            for runtime, queue in MIGRATION_QUEUES.items():
                if (runtime, queue) in workers.processes:
                    run.observations[f"{runtime}-killed-exit"] = workers.kill(runtime, queue)
        # Signals the source server accepts while no worker runs: their
        # workflow tasks are still open when the server stops.
        for name, _, starter, _, late in MIGRATION_PLAN:
            if name not in seed["runs"]:
                continue
            ack = await clients[starter]({"action": "signal", "workflow_id": seed["runs"][name]["workflow_id"],
                                          "signal": "increment", "arguments": list(late)})
            run.check(f"{name}: signal accepted on {source_release} with no worker running", ack.get("ok"), ack)
    # What the source server shows of each run, for the CLI to read back after
    # the upgrade.
    for name, original in seed["runs"].items():
        original["history"] = history_view(original["workflow_id"], original["run_id"])
        status, described = http("GET", f"/api/workflows/{original['workflow_id']}/runs/{original['run_id']}")
        original["status"] = described.get("status") if status == 200 and isinstance(described, dict) else None
        run.check(f"{name}: the source server's history is recorded for the upgrade",
                  bool(original["history"]) and original["status"] is not None,
                  {"events": len(original["history"] or []), "status": original["status"]})
    with open(os.path.join(RESULT_DIR, f"migration-{leg}-seed.json"), "w", encoding="utf8") as output:
        json.dump(seed, output, indent=2)


async def migration_verify(run, leg, source_release):
    """The upgraded server resumes, signals, queries and completes the runs."""
    with open(os.path.join(RESULT_DIR, f"migration-{leg}-seed.json"), encoding="utf8") as source:
        seed = json.load(source)
    workers = Workers(run.scope)
    # The server became ready just before this step. Server #1749: after an
    # upgrade from 3.0.x/3.1.x, workflow polls were refused for up to an hour.
    ready = time.monotonic()
    async with Client(URL, token=TOKEN, namespace="default") as api:
        clients = migration_clients(api)
        try:
            for runtime, queue in MIGRATION_QUEUES.items():
                run.observations[f"{runtime}-worker"] = workers.start(runtime, queue)
            completed = seed["runs"]["completed"]
            for name, client in clients.items():
                result = await client({"action": "result", "workflow_id": completed["workflow_id"]})
                run.check(f"completed: {name} reads the result recorded on {source_release}",
                          result.get("value") == completed["result"], result)
            _, events = history_events(completed["workflow_id"], completed["run_id"])
            run.check("completed: the original run's history is intact",
                      events.count("WorkflowStarted") == 1 and events.count("WorkflowCompleted") == 1
                      and events.count("SignalReceived") == 2, events)
            # A worker has claimed each carried run once the signal accepted
            # before the upgrade is applied in its history.
            async def carried_applied():
                counts = {}
                for name, _, _, before, _ in MIGRATION_PLAN:
                    original = seed["runs"][name]
                    events = history_events(original["workflow_id"], original["run_id"])[1]
                    counts[name] = events.count("SignalApplied") >= len(before) + 1
                return counts
            claimed = await until(carried_applied, lambda counts: all(counts.values()))
            resumed = round(time.monotonic() - ready, 1)
            run.observations["polls_resumed_seconds"] = resumed
            run.check(f"workflow polls claim the carried runs within {POLLS_RESUME_SECONDS} s of the upgraded "
                      f"server becoming ready ({resumed} s)", all(claimed.values()) and resumed <= POLLS_RESUME_SECONDS,
                      {"seconds": resumed, "limit": POLLS_RESUME_SECONDS, "claimed": claimed})
            # The CLI reads every migrated run as the source server wrote it:
            # the completed run unchanged, and each carried run's history up
            # to the upgrade as its prefix.
            for name, original in seed["runs"].items():
                check_cli_migrated(run, name, original, source_release)
            for name, runtime, starter, before, late in MIGRATION_PLAN:
                original = seed["runs"][name]
                increments = before + [late]
                expected = expected_state(increments, [], runtime)
                observed = await until(lambda s=starter, w=original["workflow_id"]: clients[s](
                    {"action": "query", "workflow_id": w, "query": "current"}),
                    lambda value: value.get("value") == expected)
                run.check(f"{name}: the upgraded server replays the run, including the signal accepted before it",
                          observed.get("value") == expected, {"expected": expected, "observed": observed})
                more = await clients[starter]({"action": "signal", "workflow_id": original["workflow_id"],
                                               "signal": "increment", "arguments": [1, "after"]})
                final = expected_state(increments + [(1, "after")], [], runtime)
                # Back to back, so one workflow task can receive both (Server #1750).
                finish = await clients[starter]({"action": "signal", "workflow_id": original["workflow_id"],
                                                 "signal": "finish", "arguments": []})
                result = await clients[other_client(starter)]({"action": "result",
                                                               "workflow_id": original["workflow_id"], "timeout": 60})
                run.check(f"{name}: the original run completes after the upgrade",
                          more.get("ok") and finish.get("ok") and result.get("value") == final,
                          {"signal": more, "finish": finish, "result": result, "expected": final})
                _, events = history_events(original["workflow_id"], original["run_id"])
                run.check(f"{name}: one run, one completion and every signal in its history",
                          events.count("WorkflowStarted") == 1 and events.count("WorkflowCompleted") == 1
                          and events.count("SignalReceived") == len(increments) + 2, events)
            fresh_id = f"{leg}-fresh-{uuid.uuid4().hex[:8]}"
            started = await clients["sdk-php"]({"action": "start", "workflow_id": fresh_id,
                                                "task_queue": MIGRATION_QUEUES["sdk-php"]})
            await clients["sdk-python"]({"action": "signal", "workflow_id": fresh_id, "signal": "set",
                                         "arguments": [3]})
            await clients["sdk-php"]({"action": "signal", "workflow_id": fresh_id, "signal": "finish",
                                      "arguments": []})
            result = await clients["sdk-python"]({"action": "result", "workflow_id": fresh_id, "timeout": 60})
            run.check("a new run completes on the upgraded server",
                      started.get("ok") and result.get("value") == expected_state([], [3], "sdk-php"), result)
            # Waterline on the upgraded server lists and shows every run,
            # migrated or new.
            operator, viewer = waterline_sessions(run)
            shown = {name: (seed["runs"][name], expected_state(before + [late, (1, "after")], [], runtime),
                            ["increment"] * (len(before) + 2) + ["finish"])
                     for name, runtime, _, before, late in MIGRATION_PLAN}
            shown["completed"] = (completed, completed["result"], ["set", "finish"])
            shown["fresh"] = ({"workflow_id": fresh_id, "run_id": started.get("run_id")},
                              expected_state([], [3], "sdk-php"), ["set", "finish"])
            for name, (original, state, signals) in shown.items():
                check_waterline_run(run, f"{name} on Waterline after {leg}", operator, original["workflow_id"],
                                    original["run_id"], "completed", signals=signals, query=state, viewer=viewer)
            check_viewer_refused(run, f"completed on Waterline after {leg}", viewer, completed["workflow_id"],
                                 completed["run_id"])
        finally:
            workers.stop_all()


async def main():
    scope = sys.argv[1] if len(sys.argv) > 1 else ""
    if scope in ("migration-seed", "migration-verify") and len(sys.argv) == 4:
        leg, source_release = sys.argv[2], sys.argv[3]
        run = Run(f"migration-{leg}-{scope.rsplit('-', 1)[1]}")
        run.observations["source_release"] = source_release
        step = migration_seed if scope == "migration-seed" else migration_verify
        try:
            await step(run, leg, source_release)
        except Exception as error:  # noqa: BLE001 - recorded as a failed check
            run.check("runner completed without an unexpected error", False, repr(error))
        return 0 if run.write() else 1
    run = Run(scope)
    scopes = {"signals-queries": signals_queries, "nexus": nexus}
    if scope not in scopes:
        print(__doc__, file=sys.stderr)
        return 2
    try:
        await scopes[scope](run)
    except Exception as error:  # noqa: BLE001 - recorded as a failed check
        run.check("runner completed without an unexpected error", False, repr(error))
    return 0 if run.write() else 1


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
