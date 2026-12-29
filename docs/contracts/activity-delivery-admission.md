# Native activity delivery admission

Native advertises `server_capabilities.activity_delivery_release_v1` with
`supported: true`, `version: 1` and `receipt_retention_seconds: 600`. Workers
that implement this contract include `activity_delivery_release_v1` in their
registration capabilities. Use the registration response's `registration_token`
for the new operations. A poll with `admission_required: true` reserves an
ordinary remote activity for that worker. It includes the usual task and queue
fields, a fresh `activity_attempt_id`, its proposed `attempt_number`, and the
provisional `lease_expires_at`.

**A reservation lasts 10 seconds.** If its worker is gone, another one gets the
activity after that, with no attempt used. Only `admit` gives it the activity's
ordinary lease.

The same goes for a cancelled run and its cleanup, but there a reservation takes at
most a third of the cleanup time that is left: a cleanup of 30 seconds allows for two
lost workers in a row. The lease in the answer to `admit` is that of an
[activity of the cleanup](worker-cancellation.md#activities).

**Count a reservation from the moment when the poll's answer arrives:**
`lease_expires_at` minus `server_time` is the time that is left. Don't subtract how
long the poll was open, and don't compare `lease_expires_at` with the worker's own
clock. If in doubt, confirm: a confirmation that comes too late is refused with a
`409`, and nothing has started.

A worker may have reserved an activity when the run is cancelled:

- **What the cancellation leaves open is admitted as before:** an activity in a
  shielded scope, and one with the `abandon` policy. One with `abandon` is admitted even
  after the cancelled run has closed, see
  [Cancellation in a worker](worker-cancellation.md#activities).
- **What it may still end is refused** with `409 activity_delivery_cancelled`,
  until the workflow has its cancellation. No other worker gets the activity in
  that time either. If the cancellation leaves it open after all, it is offered
  again at once.

A refused admission ends the reservation. The activity is back in its queue at
once, and the worker has nothing to release. Only a request that doesn't hold the
reservation (`stale_activity_delivery`, or a registration that is over) changes nothing.

While the reservation is live, send one of these worker-plane requests with
`activity_attempt_id`, `lease_owner`, and `registration_token` in the JSON body.
Use the same namespace and worker credentials as the poll.

| Request | Successful outcome |
| --- | --- |
| `POST /api/worker/activity-tasks/{task_id}/admit` | `admitted`, with the task and attempt IDs, lease owner, confirmed attempt number, lease expiry and deadlines |
| `POST /api/worker/activity-tasks/{task_id}/release` | `released`, with the task and attempt IDs and the original lease owner |

Wait for a live admission acknowledgment before invoking the activity callback.
Admission records the existing `ActivityStarted` event and starts the attempt's
start-to-close and heartbeat clocks. Then use the ordinary activity operations
with the admitted attempt ID. Before admission, heartbeat, lease renewal and
outcome reporting cannot act on the reservation. Retrying an ambiguous admit
uses the original fence. If the first one was refused, the answer is
`409 stale_activity_delivery`. If it already admitted a still-live attempt, the reply
reports its existing grant without starting a second attempt or moving deadlines.

A worker can release a delivery it has yet to admit, also after its run was
cancelled. Release returns
the logical activity to its existing queue and preserves its idempotency key,
schedule deadlines and next application attempt number. Its next delivery has
a new attempt ID. Release writes a transport receipt outside workflow history.
It records neither an activity failure nor an application retry. A repeat with
the exact original fence returns the earlier receipt during retention, including
after the task has been leased again. A first release after admission is
refused. Expiry or incarnation-fenced deregistration returns a still-provisional
delivery once. When expiry wins, a late release is refused. Business deadlines
and terminal cancellation still take precedence.

Polls without the negotiated capability, existing admitted leases, local
activities, worker-session activities, and inline continuation claims keep
their current protocol. The workflow history vocabulary and shape stay
unchanged.

The separate [Avro JSON arguments profile](avro-json-activity-poll.md) defines
the optional response representation for arguments on an eligible provisional
activity poll.
