"""Python application fixture for native-sdk-published-artifacts.sh.

Runs with the published ``durable-workflow`` package that the probe image
installed from PyPI. ``worker <queue> [worker-id]`` serves the same Counter
workflow as the PHP fixture, plus an authored Nexus caller workflow and the
Nexus service activity it calls.
"""
import asyncio
import importlib.metadata
import json
import os
import signal
import sys

from durable_workflow import Client, Worker, activity, workflow

COUNTER = "conformance.native.counter"
CALLER = "conformance.native.nexus-caller"
INVOICE = "conformance.native.invoice"


def state(increments, sets):
    count = sets[-1] if sets else 0
    for by, _label in increments:
        count += by
    return {"count": count, "increments": [list(item) for item in increments], "sets": list(sets),
            "runtime": "sdk-python"}


@workflow.defn(name=COUNTER)
class Counter:
    def __init__(self):
        self.increments = []
        self.sets = []
        self.finished = False

    @workflow.signal("increment")
    def increment(self, by: int, label: str):
        self.increments.append([by, label])

    @workflow.signal("set")
    def set(self, value: int):
        self.sets.append(value)

    @workflow.signal("finish")
    def finish(self):
        self.finished = True

    @workflow.query("current")
    def current(self):
        return state(self.increments, self.sets)

    def run(self, context):
        yield context.wait_condition(lambda: self.finished, key="counter-finish")
        return state(self.increments, self.sets)


@workflow.defn(name=CALLER)
class NexusCaller:
    def run(self, context, order, operation="create"):
        result = yield context.call_nexus_service("billing", "invoices", operation, [{"order": order}],
                                                  target_namespace="billing")
        return {"result": result.result, "service_call_id": result.service_call_id, "caller_runtime": "sdk-python"}


@activity.defn(name=INVOICE)
def invoice(request):
    """The service an activity_execution operation runs; each invocation is logged once."""
    print(json.dumps({"event": "service-invoked", "activity": INVOICE, "order": request.get("order"), "pid": os.getpid()}),
          file=sys.stderr, flush=True)
    return {"order": request.get("order"), "service_runtime": "sdk-python"}


async def main():
    if len(sys.argv) < 3 or sys.argv[1] != "worker":
        print("usage: native-sdk-python.py worker <queue> [worker-id]", file=sys.stderr)
        sys.exit(2)
    queue = sys.argv[2]
    worker_id = sys.argv[3] if len(sys.argv) > 3 else None
    async with Client(os.environ["DW_NATIVE_SERVER_URL"], token=os.getenv("DW_NATIVE_AUTH_TOKEN", "dev-token"),
                      namespace=os.getenv("DW_NATIVE_NAMESPACE", "default")) as api:
        worker = Worker(api, task_queue=queue, workflows=[Counter, NexusCaller], activities=[invoice],
                        worker_id=worker_id, poll_timeout=1, heartbeat_interval=10)
        loop = asyncio.get_running_loop()
        for signum in (signal.SIGTERM, signal.SIGINT):
            loop.add_signal_handler(signum, lambda: asyncio.create_task(worker.stop()))
        print(json.dumps({"registered": True, "pid": os.getpid(),
                          "sdk_version": importlib.metadata.version("durable-workflow")}), flush=True)
        await worker.run()


if __name__ == "__main__":
    asyncio.run(main())
