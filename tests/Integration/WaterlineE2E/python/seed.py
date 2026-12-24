"""Start the Python-authored runs and the schedules the browser tests read,
then wait until every run the tests expect, Go-authored ones included, has
reached its state (server#1691).

Runs, by workflow ID:

- py-greeting-001 to -055: completed, more than one list page.
- py-payment-declined, py-payment-redrive: failed after three activity
  attempts.
- py-approval-*: waiting for the "approve" signal.
- py-booking-refund: waiting on a timer; its cleanup fails when it is cancelled.
- py-long-history: completed with more than one history page.
- go-order-completed-1 to -5 (started by the Go worker): completed.
- go-order-timer, go-order-update (started by the Go worker): waiting on a
  timer.

Schedules: e2e-nightly-report (active) and e2e-weekly-cleanup (paused).
"""

from __future__ import annotations

import asyncio
import os
import sys
import time

import httpx
from durable_workflow import Client, ScheduleAction, ScheduleSpec

PYTHON_QUEUE = "waterline-e2e-python"
GREETINGS = [f"py-greeting-{index:03d}" for index in range(1, 56)]
APPROVALS = [
    "py-approval-signal",
    "py-approval-cancel",
    "py-approval-terminate",
    "py-approval-repair",
    "py-approval-viewer",
    "py-approval-keyboard",
    "py-approval-csrf",
]
PAYMENTS = ["py-payment-declined", "py-payment-redrive"]
DEADLINE_SECONDS = 240


async def start_runs(client: Client) -> None:
    starts = [("e2e.greeting", workflow_id, [f"guest {workflow_id[-3:]}"]) for workflow_id in GREETINGS]
    starts += [("e2e.payment", workflow_id, [f"order-{workflow_id}"]) for workflow_id in PAYMENTS]
    starts += [("e2e.approval", workflow_id, [workflow_id]) for workflow_id in APPROVALS]
    starts.append(("e2e.booking", "py-booking-refund", ["py-booking-refund"]))
    starts.append(("e2e.long-history", "py-long-history", [180]))
    for workflow_type, workflow_id, arguments in starts:
        await client.start_workflow(
            workflow_type=workflow_type,
            task_queue=PYTHON_QUEUE,
            workflow_id=workflow_id,
            input=arguments,
        )
    print(f"started {len(starts)} Python runs", flush=True)


async def create_schedules(client: Client) -> None:
    await client.create_schedule(
        schedule_id="e2e-nightly-report",
        spec=ScheduleSpec(cron_expressions=["0 3 * * *"], timezone="UTC"),
        action=ScheduleAction(workflow_type="e2e.greeting", task_queue=PYTHON_QUEUE, input=["nightly report"]),
        overlap_policy="skip",
        note="Created by the Waterline end-to-end seed.",
    )
    await client.create_schedule(
        schedule_id="e2e-weekly-cleanup",
        spec=ScheduleSpec(cron_expressions=["0 4 * * 0"], timezone="UTC"),
        action=ScheduleAction(workflow_type="e2e.greeting", task_queue=PYTHON_QUEUE, input=["weekly cleanup"]),
        paused=True,
        note="Paused until the end-to-end tests resume it.",
    )
    print("created 2 schedules", flush=True)


def expected_states() -> dict[str, tuple[str, str | None]]:
    """Workflow ID to (status bucket, wait kind or None)."""
    states: dict[str, tuple[str, str | None]] = {}
    for workflow_id in GREETINGS + ["py-long-history"]:
        states[workflow_id] = ("completed", None)
    for workflow_id in PAYMENTS:
        states[workflow_id] = ("failed", None)
    for workflow_id in APPROVALS:
        states[workflow_id] = ("running", "condition")
    for index in range(1, 6):
        states[f"go-order-completed-{index}"] = ("completed", None)
    for workflow_id in ("go-order-timer", "go-order-update", "py-booking-refund"):
        states[workflow_id] = ("running", "timer")
    return states


async def wait_for_states(server: str, token: str) -> None:
    pending = expected_states()
    headers = {
        "Authorization": f"Bearer {token}",
        "X-Durable-Workflow-Control-Plane-Version": "2",
        "X-Namespace": "default",
    }
    deadline = time.monotonic() + DEADLINE_SECONDS
    last: dict[str, str] = {}
    async with httpx.AsyncClient(base_url=server, headers=headers, timeout=10.0) as http:
        while pending:
            for workflow_id, (status, wait_kind) in list(pending.items()):
                response = await http.get(f"/api/workflows/{workflow_id}")
                if response.status_code == 404:
                    last[workflow_id] = "not started"
                    continue
                response.raise_for_status()
                describe = response.json()
                observed = (describe.get("status_bucket"), describe.get("wait_kind"))
                last[workflow_id] = f"{observed[0]} waiting on {observed[1]}"
                if observed[0] == status and (wait_kind is None or observed[1] == wait_kind):
                    del pending[workflow_id]
            if not pending:
                break
            if time.monotonic() > deadline:
                for workflow_id in sorted(pending):
                    print(f"{workflow_id}: expected {pending[workflow_id]}, last {last.get(workflow_id)}", file=sys.stderr)
                raise SystemExit("runs did not reach their expected states in time")
            await asyncio.sleep(1)
    print("every run reached its expected state", flush=True)


async def wait_for_server(server: str) -> None:
    deadline = time.monotonic() + 60
    async with httpx.AsyncClient(base_url=server, timeout=5.0) as http:
        while True:
            try:
                if (await http.get("/api/ready")).status_code == 200:
                    return
            except httpx.TransportError:
                pass
            if time.monotonic() > deadline:
                raise SystemExit("the Server did not become ready")
            await asyncio.sleep(1)


async def main() -> None:
    server = os.environ["DW_SERVER_URL"]
    token = os.environ["DW_OPERATOR_TOKEN"]
    await wait_for_server(server)
    async with Client(server, control_token=token) as client:
        await start_runs(client)
        await create_schedules(client)
    await wait_for_states(server, token)


if __name__ == "__main__":
    asyncio.run(main())
