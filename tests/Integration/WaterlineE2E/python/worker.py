"""The Python worker for the Waterline end-to-end tests (server#1691).

It serves these workflows on the waterline-e2e-python task queue with the
published Python SDK:

- e2e.greeting: one activity, then completes.
- e2e.payment: an activity that always fails, retried three times, so the
  run fails with the activity's error.
- e2e.approval: waits for the "approve" signal; answers the "status" query.
- e2e.long-history: forty sequential activities, enough history to page.
"""

from __future__ import annotations

import asyncio
import logging
import os

from durable_workflow import ActivityRetryPolicy, Client, Worker, activity, workflow

TASK_QUEUE = "waterline-e2e-python"


class PaymentDeclined(Exception):
    """The card processor refused the charge."""


@activity.defn(name="e2e.greet")
def greet(name: str) -> str:
    return f"Hello, {name}!"


@activity.defn(name="e2e.charge-card")
def charge_card(order_id: str) -> str:
    raise PaymentDeclined(f"card declined for {order_id}")


@activity.defn(name="e2e.step")
def step(index: int) -> int:
    return index * 2


@workflow.defn(name="e2e.greeting")
class GreetingWorkflow:
    def run(self, ctx, name="Waterline"):
        return (yield ctx.schedule_activity("e2e.greet", [name]))


@workflow.defn(name="e2e.payment")
class PaymentWorkflow:
    def run(self, ctx, order_id):
        return (
            yield ctx.schedule_activity(
                "e2e.charge-card",
                [order_id],
                retry_policy=ActivityRetryPolicy(max_attempts=3, backoff_seconds=[1]),
                start_to_close_timeout=30,
            )
        )


@workflow.defn(name="e2e.approval")
class ApprovalWorkflow:
    def __init__(self) -> None:
        self.approved_by: str | None = None

    @workflow.signal("approve")
    def approve(self, by: str) -> None:
        self.approved_by = by

    @workflow.query("status")
    def status(self) -> dict:
        return {"approved": self.approved_by is not None, "approved_by": self.approved_by}

    def run(self, ctx, request_id):
        yield ctx.wait_condition(lambda: self.approved_by is not None, key="approved")
        return {"request": request_id, "approved_by": self.approved_by}


@workflow.defn(name="e2e.long-history")
class LongHistoryWorkflow:
    def run(self, ctx, steps=40):
        total = 0
        for index in range(steps):
            total += yield ctx.schedule_activity("e2e.step", [index])
        return total


async def main() -> None:
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(name)s %(levelname)s %(message)s")
    async with Client(
        os.environ["DW_SERVER_URL"],
        worker_token=os.environ["DW_WORKER_TOKEN"],
        control_token=os.environ["DW_OPERATOR_TOKEN"],
    ) as client:
        worker = Worker(
            client,
            task_queue=TASK_QUEUE,
            worker_id="waterline-e2e-python-worker",
            workflows=[GreetingWorkflow, PaymentWorkflow, ApprovalWorkflow, LongHistoryWorkflow],
            activities=[greet, charge_card, step],
            poll_timeout=10.0,
            max_concurrent_workflow_tasks=20,
            max_concurrent_activity_tasks=20,
        )
        await worker.run()


if __name__ == "__main__":
    asyncio.run(main())
