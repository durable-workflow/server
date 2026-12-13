# Avro JSON arguments on provisional activity polls

Native 3.43.0 ships an opt-in Avro JSON response for the arguments of an
authenticated provisional activity poll. Binary Avro remains the default.
3.43.0 omits the capability from discovery and worker registration responses.
The advertisement contract below applies to releases that implement the
descriptor. The installed 3.43.0 image verifies the response and rollback
behavior described here. [Qualification on Server #1598](https://github.com/durable-workflow/server/issues/1598#issuecomment-7477200199)

## Discovery

When a server advertises this profile, it publishes the following member under
`worker_protocol.server_capabilities` in `GET /api/cluster/info` and under
`server_capabilities` in the worker registration response. Advertising requires
the profile to be enabled on the serving instance and worker authentication to
be enforced.

```json
{
  "avro_json_activity_arguments_v1": {
    "supported": true,
    "version": 1
  },
  "avro_json_activity_arguments_v2": {
    "supported": true,
    "version": 2
  }
}
```

Both members name the same projection. Version 2, since
[#1794](https://github.com/durable-workflow/server/issues/1794), is the
promise that maps arrive in their stored order ([map order](#map-order)).
Version 1 stays advertised for workers that already list it.

A discovery-driven worker treats an absent or malformed member, a value of
`supported` other than literal `true`, or an unknown version as unavailable.
Confirm the descriptor on registration before requesting projected arguments.
This confirmation matters when requests can reach different instances during
a rollout. If a response uses the existing capabilities digest, resolve it
against that request's capabilities snapshot. An unresolved digest gives the
worker no affirmative support until it recovers the descriptor through the
existing discovery procedure. [Server capabilities digest](server-capabilities-digest.md)

An enabled instance includes the profile in its common capabilities digest
for successful authenticated worker replies. Discovery can also list other
features that require their own registration negotiation, such as workflow
task turns. A registration reply whose capability object differs from the
common snapshot carries the full object. The digest changes when the profile
is withdrawn.

## Worker registration and polling

A worker that supports both argument encodings includes
`avro_json_activity_arguments_v2` (or `avro_json_activity_arguments_v1`) and
`activity_delivery_release_v1` in the flat `capabilities` array in
`POST /api/worker/register`. The first flag requests the alternate argument
representation; either version grants the same projection. List version 2
only when its descriptor is advertised. The second requests the
existing provisional delivery and admission contract. Use the
`registration_token` from that registration in the JSON body of
`POST /api/worker/activity-tasks/poll`, with the same worker identity, queue,
namespace, and worker credentials. Use the existing worker protocol
negotiation. The installed qualification used protocol 1.20.

The server checks the exact live registration, the capability captured at
claim time, and the retained provisional delivery before encoding and again
before returning the result. A replacement registration uses its own token
and gains projection eligibility on a delivery bound to that registration.
Request headers, discovery, and a saved poll receipt convey no registration
authority. The capabilities digest continues to negotiate metadata only.

## Reply interpretation

The profile applies only to `task.arguments` on an ordinary activity poll
with `poll_status: "leased"` and `task.admission_required: true`. The response
is still `application/json`. The provisional delivery, lease fields, poll
receipt, and the requirement to admit before invoking the activity callback
follow the [activity delivery admission contract](activity-delivery-admission.md).

Read the `codec` on each reply, including retries for the same poll request
ID. The binary envelope uses `{"codec":"avro","blob":"…"}`. The alternate
envelope has `codec: "avro-json"` and a `value` member containing one datum in
the [fixed Value schema](../../schema/durable_workflow.protocol.Value.v1.avsc).
Avro JSON uses fully qualified named union branches. Preserve the full signed
64-bit precision of `LongValue.long`. For `BytesValue.bytes`, code points
U+0000 through U+00FF represent byte values 0 through 255 after JSON decoding.
The following arguments contain one long.

```json
{
  "codec": "avro-json",
  "value": {
    "value": {
      "durable_workflow.protocol.ArrayValue": {
        "items": [
          {
            "value": {
              "durable_workflow.protocol.LongValue": {
                "long": 9007199254740993
              }
            }
          }
        ]
      }
    }
  }
}
```

Workflow polls, completion-carried and offer-based deliveries, worker-session
and local activities, already admitted attempts, and other payload fields keep
their existing representations. Protected frames and external references
remain opaque. Activity arguments in storage and poll receipts remain binary.
History, export, replay, and request payload admission keep their existing
contracts. The profile grants no Avro JSON ingress.

## Map order

Each map's members are written in the order of the stored binary's entries,
at every depth. The arguments are stored as the workflow worker wrote them,
in binary or Avro JSON ([ingress map order](avro-json-ingress.md#map-order)),
so an activity sees the order its caller wrote. Converting the members back
to binary in the order received gives the stored bytes. A repeated stored key
is read at its first position with its last value.

Native has written stored order since this projection shipped. Version 2
records the promise.

## Bounds and binary fallback

The projector validates a complete inline binary Value before expansion. It
allows at most 64 levels below the root and 16,384 logical Values including
the root. Both the base64 input and the serialized alternate argument envelope
must fit within `DW_MAX_PAYLOAD_BYTES` and any configured
`DW_V2_LIMIT_PAYLOAD_SIZE_BYTES` ceiling. The entire uncompressed alternate
reply, including room for capabilities-digest metadata, must fit within
`DW_MAX_PAYLOAD_BYTES` before transport compression. Native defaults the
payload ceiling to 2 MiB.

An opt-in worker must still accept binary. When the poll can deliver a task,
missing or malformed projection credentials, a stale or different
registration, a delivery without the negotiated capability, unavailable
encoding or authority checks, and any exceeded bound return the ordinary
binary response. The existing poll rules still govern authorization, stale
workers, empty responses, and delivery expiry. Older clients can continue to
use the original binary path with their current registration.

## Rollback

`DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED` is a startup setting. It defaults
off. Unset, `false`, or `0` keeps binary responses. Explicit `true` or `1`
allows the projection only for an eligible delivery with the opt-in
registration. Native refuses invalid values at startup.

Restart with the switch disabled to restore binary responses. An existing
registration and its eligible provisional delivery need no re-registration
or data conversion. The installed 3.43.0 amd64 qualification also returned
the same binary delivery and receipt after rolling the same SQLite database
back to 3.42.0. A discovery-driven worker uses binary after the advertised
descriptor is withdrawn. Live activation remains a separate operational
decision.
