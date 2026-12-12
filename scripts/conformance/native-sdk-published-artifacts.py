"""Drive a published native Server through published SDK packages.

Runs inside the probe image that native-sdk-published-artifacts.sh builds from
Packagist and PyPI. Every product call goes through an installed SDK: the
PHP SDK through native-sdk-php.php, the Python SDK in process. Raw HTTP is
used only for catalog setup, history reads and the malformed-request cells,
which no SDK lets an application send.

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
    return {
        "server_version": os.getenv("DW_SERVER_VERSION"),
        "server_image": os.getenv("DW_SERVER_IMAGE"),
        "php_sdk": {"package": "durable-workflow/sdk", "version": php_version, "channel": "packagist"},
        "python_sdk": {"package": "durable-workflow", "version": importlib.metadata.version("durable-workflow"),
                       "channel": "pypi"},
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
    """Signals and queries across PHP/Python workers and PHP/Python clients."""
    workers = Workers()
    async with Client(URL, token=TOKEN, namespace="default") as api:
        python = PythonClient(api)

        async def php(request):
            return await asyncio.to_thread(php_client, request)

        clients = {"sdk-php": php, "sdk-python": python}
        try:
            for runtime in ("sdk-php", "sdk-python"):
                queue = f"native-sq-{runtime}-{uuid.uuid4().hex[:6]}"
                run.observations[f"{runtime}-worker"] = workers.start(runtime, queue)
                cells = {}
                for name, client in clients.items():
                    other = clients["sdk-python" if name == "sdk-php" else "sdk-php"]
                    workflow_id = f"native-sq-{runtime}-{name}-{uuid.uuid4().hex[:8]}"
                    started = await client({"action": "start", "workflow_id": workflow_id, "task_queue": queue})
                    cell = f"{runtime}-worker/{name}-client"
                    if not run.check(f"{cell}: start", started.get("ok") and started.get("run_id"), started):
                        continue
                    run_id = started["run_id"]
                    # Ordered delivery from two clients, each acknowledged before the next.
                    sends = [(client, "increment", [2, "a"]), (other, "increment", [3, "b"]),
                             (client, "set", [10]), (other, "increment", [1, "c"])]
                    acks = [await sender({"action": "signal", "workflow_id": workflow_id, "signal": signal,
                                          "arguments": arguments}) for sender, signal, arguments in sends]
                    run.check(f"{cell}: four signals from both clients acknowledged", all(a.get("ok") for a in acks),
                              acks)
                    expected = expected_state([(2, "a"), (3, "b"), (1, "c")], [10], runtime)
                    for observer_name, observer in ((name, client), ("cross", other)):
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
                    expected = expected_state([(2, "a"), (3, "b"), (1, "c"), (5, "d")], [10], runtime)
                    observed = await until(lambda c=cell: c["other"]({"action": "query", "workflow_id": c["workflow_id"],
                                                                     "query": "current"}),
                                           lambda value: value.get("value") == expected)
                    run.check(f"{label}: replacement worker replays history and answers the query",
                              observed.get("value") == expected, {"expected": expected, "observed": observed})
                    # Unknown and malformed requests through the SDKs.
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
                    status, body = http("POST", f"/api/workflows/{cell['workflow_id']}/signal/increment",
                                        raw=b'{"input": ')
                    run.check(f"{label}: an unparseable signal body is refused", status in (400, 422),
                              {"status": status, "body": body})
                    _, events = history_events(cell["workflow_id"], cell["run_id"])
                    run.check(f"{label}: refused signals leave no history",
                              events.count("SignalReceived") == 5, events)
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
                    for client_name, client in (("own", cell["client"]), ("cross", cell["other"])):
                        closed = await client({"action": "query", "workflow_id": cell["workflow_id"], "query": "current"})
                        run.observations[f"{label}-{client_name}-completed-query"] = closed
                        run.check(f"{label}: {client_name} query on the completed run returns its final state",
                                  closed.get("value") == expected, {"expected": expected, "observed": closed})
                    _, events = history_events(cell["workflow_id"], cell["run_id"])
                    run.check(f"{label}: history keeps one completion and six received signals",
                              events.count("WorkflowCompleted") == 1 and events.count("SignalReceived") == 6, events)
        finally:
            workers.stop_all()


NEXUS_OPERATIONS = {
    # Native dispatches activity_execution and invocable_http handlers.
    "create": {"handler_binding_kind": "activity_execution", "handler_target_reference": "billing.invoice",
               "handler_binding": {"activity_type": "billing.invoice", "queue": "billing"},
               "deadline_policy": {"timeout_seconds": 300}},
    "expire": {"handler_binding_kind": "activity_execution", "handler_target_reference": "billing.invoice",
               "handler_binding": {"activity_type": "billing.invoice", "queue": "billing"},
               "deadline_policy": {"timeout_seconds": 1}},
    # Workflow-bound handlers are refused by native (Server #794).
    "start-invoice": {"handler_binding_kind": "start_workflow", "handler_target_reference": "billing.invoice",
                      "handler_binding": {"workflow_type": "billing.invoice", "queue": "billing"}},
}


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

        # Workflow-bound handler kinds are refused explicitly, not accepted.
        for name, caller in (("PHP", php), ("Python", python)):
            bound = await caller({"action": "service-execute", "operation": "start-invoice",
                                  "arguments": [{"order": "o-3"}], **target})
            run.observations[f"{name}-workflow-bound"] = bound
            refusal = bound.get("status") == 501 or bound.get("reason") == "rust_capability_not_implemented"
            run.check(f"{name} SDK sees native refuse a workflow-bound handler", not bound.get("accepted") and refusal,
                      bound)

        # Authored caller workflows: native does not run them yet (Server #1746).
        workers = Workers()
        try:
            for runtime in ("sdk-php", "sdk-python"):
                queue = f"native-nexus-{runtime}-{uuid.uuid4().hex[:6]}"
                workers.start(runtime, queue, namespace="orders")
                workflow_id = f"native-nexus-caller-{runtime}-{uuid.uuid4().hex[:8]}"
                started = await PythonClient(orders)({"action": "start", "workflow_type": CALLER,
                                                      "workflow_id": workflow_id, "task_queue": queue,
                                                      "input": ["o-4"]})
                await asyncio.sleep(6)
                _, events = history_events(workflow_id, started.get("run_id"), namespace="orders")
                described = await PythonClient(orders)({"action": "describe", "workflow_id": workflow_id})
                run.observations[f"{runtime}-authored-caller"] = {"start": started, "events": events,
                                                                  "describe": described}
                run.check(f"{runtime} authored caller: native admits no service call from workflow code",
                          started.get("ok") and not any(str(e).startswith("ServiceCall") for e in events)
                          and described.get("status") not in ("completed", "failed"),
                          {"events": events, "describe": described})
        finally:
            workers.stop_all()
        # The PHP SDK refuses locally because native does not advertise
        # start_service_operation; the Python SDK sends the command and native
        # refuses it.
        for runtime, marker in (("sdk-php", "service_operations_unavailable"),
                                ("sdk-python", "unsupported_workflow_command")):
            path = [name for name in os.listdir(RESULT_DIR) if name.startswith(f"worker-{runtime}-native-nexus")]
            text = "".join(open(os.path.join(RESULT_DIR, name), encoding="utf8").read() for name in path)
            run.check(f"{runtime} authored caller: the worker reports {marker}", marker in text, text[-1500:])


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
