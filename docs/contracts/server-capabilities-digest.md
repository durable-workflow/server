# Server capabilities digest (opt-in)

Every worker-plane JSON answer carries `server_capabilities`, as PHP's
`WorkerProtocol::json` requires. A completion that carries a poll
(`activity_poll` or `workflow_poll`) carries a second copy inside its `answer`.
The object is about 19 KB (17 KB when the digest was added), so it is most of a
worker's response bytes. In a lab run of the standard one-activity workflow it
was about 306 KB of the 385 KB of responses per workflow.

## Request

A worker opts in by sending

```
X-Durable-Workflow-Server-Capabilities-Digest: <digest>|none
```

on worker-plane requests. The value is the digest of the capabilities the
worker holds, or `none` if it holds none yet. A request without the header
receives the full capabilities objects.

## Answer

For an opted-in request, the server compares the request's header with the
digest of its current capabilities.

- **Match:** each copy of the current capabilities in the answer is replaced by
  the digest string. That covers the top level and up to two objects deep, as in
  a carried poll's `answer`.
- **No match:** each copy is sent in full with one added member, `digest`. Its
  value is the digest of the capabilities without that member.
- Every opted-in answer also carries the current digest in the same response
  header.

The digest is `sha256:` followed by the lowercase hex SHA-256 of the
capabilities' compact JSON. A `server_capabilities` value that differs from the
current capabilities is never replaced.

## Which object a digest names

A digest names the **answer capabilities**: the object every worker-plane
answer carries as `server_capabilities`, a carried poll's `answer` included,
except a registration answer (#2017). It is the same for every worker,
whatever protocol version the worker sends or negotiated at registration, and
it changes only with the server's configuration: the external payload
transport and the advertised response projections.

Three objects are in play, and they differ on purpose:

| Object | Where | What it holds |
| --- | --- | --- |
| Answer capabilities | `server_capabilities` on polls, completions, heartbeats, sessions and the other worker answers; `worker_protocol.answer_capabilities` in `GET /api/cluster/info` | The base worker capabilities and the advertised response projections. A digest string names this object. |
| Registration answer | `server_capabilities` on `POST /api/worker/register` | The base capabilities plus what that registration negotiated, for example workflow task turns at protocol 1.24, the task delivery descriptor, grouped condition waits or the failure cause chain bounds. It can differ from the answer capabilities and is never replaced by a digest. |
| Full set | `worker_protocol.server_capabilities` in `GET /api/cluster/info` | Every member a worker can use or negotiate on this server: the answer capabilities plus every negotiable member that is switched on. A worker reads it to decide what to offer at registration. |

`GET /api/cluster/info` also publishes `worker_protocol.answer_capabilities_digest`,
the digest of the answer capabilities, so a worker can check that the object it
read is the one a digest string names.

## Resolving a digest string: per request

The server replaces copies only with the digest **that request sent**. A digest
string in an answer therefore always names the capabilities the worker held when
it sent that request, never a value it learned later.

Requests can overlap. A worker can have a completion in flight under digest
`D1` while another answer moves it to `D2`; this happens during a rolling
deploy, or when the capabilities change at run time. A worker must handle this:

- Capture the digest and the capabilities object when it sends each request.
- Resolve a digest string in that request's answer against the captured pair,
  not against whatever it holds when the answer arrives.
- Learn a newer digest only from a tagged full copy, and use it for requests
  sent afterwards.

A worker that keeps only its latest digest would reject a correct `D1` answer
that arrives after it switched to `D2`. If that answer came after the server
had already committed the request, the worker would lose a committed outcome.

A digest string that matches neither the digest captured for that request nor a
tagged copy in the same answer means the worker cannot resolve it. That should
not happen, but a worker must recover from it without losing work.

## Recovering from a digest the worker cannot resolve

Never repeat a request that may have changed state just to get the
capabilities again. That covers completions, failure reports, heartbeats that
record progress, starts and signals. A repeated request is not the same as the
original: a workflow-task completion's answer can carry the next leased task
(`activity_poll.answer` or `workflow_poll.answer`), and the server answers the
repeat as a duplicate, without that task. The task then stays leased to nobody
until its lease expires.

Instead, a worker that receives a success answer naming a digest it cannot
resolve:

1. **Keeps and processes that answer as received.** Everything in it except the
   capabilities object is valid: the outcome, receipts, and any carried task.
2. **Reads the capabilities separately** with a read-only call,
   `GET /api/cluster/info`, and takes `worker_protocol.answer_capabilities`,
   the object the digest names. It uses that object in place of the digest
   string in this answer. `worker_protocol.server_capabilities` is the full
   set, a superset, so a worker must not use it in place of a digest string
   on a server that sends `answer_capabilities`. A server before Native 3.72.0
   doesn't send `answer_capabilities`; against one, the worker uses
   `server_capabilities`.
3. **Forgets its held digest**, so its next request sends `none` and learns a
   tagged copy again. Alternatively, when `answer_capabilities_digest` equals
   the digest it could not resolve, it may hold that pair for later requests.

Only a task poll, which is safe to repeat, may instead be sent again without
the header to get the full object.

In an error answer, a digest the worker cannot resolve is dropped; the HTTP
error is the answer and is never replaced or repeated.

## Compatibility and layering

Servers that do not support the header ignore it and always answer in full, so
a worker that sends it works against both.

On the server, the digest layer runs after the worker envelope is complete and
inside response compression. Compression then encodes the smaller body. The
digest layer never rewrites an already-encoded body.

The layer renders the capabilities' compact JSON and digest once, not per
answer (#1877). They are cached per external payload transport manifest, the
only member read from configuration, and per set of advertised response
projections. A change to either renders them again, so the digest changes
exactly when the capabilities do.

Handlers do not build the object either (#1916). A handler puts a slot where
the object goes: a short string with a random per-process nonce that names the
document (the base capabilities, or those with a set of advertised
projections). The digest layer writes the cached compact text of that document
in the slot's place, or the digest or the tagged copy for a worker that opted
in. An answer is the same bytes it was when handlers built the object. A
response projection measures an answer with each slot as its text, so its
bounds are unchanged.

A slot is never stored. Receipts, remembered poll answers and task payloads are
written before an answer gets its capabilities, and a replay adds them afresh.
Should an answer ever replay a slot an earlier process stored (another nonce),
the layer still writes it from its index, as the current text of the document
it names, wherever it is the value of a `server_capabilities` member, the only
place a handler puts one. A worker never receives a slot.

The OpenAPI document (`worker-protocol-api.openapi.yaml`, version 99 and later)
describes the header as `ServerCapabilitiesDigestHeader`, a digest string as
`ServerCapabilitiesDigest`, and the opt-in as
`x-durable-workflow-server-capabilities-digest`. From version 108 the extension
names the object a digest names and the fallback read
(`named_object`, `fallback_read`, `fallback_digest`). The cluster-info envelope
schema describes `worker_protocol.answer_capabilities` and
`answer_capabilities_digest`.

## Why the opt-in stays

The full object cannot be dropped from answers for workers that do not send the
header (#1877). PHP Server's `WorkerProtocol::json` put it on every worker
answer, and released SDKs still read it from task answers, not only from
registration or `GET /api/cluster/info`:

| SDK | Reads `server_capabilities` from | Sends the header since |
| --- | --- | --- |
| Go | `GET /api/cluster/info` and the registration answer only | not yet |
| PHP | every answer; it requires the object in a carried poll's `answer` and in the `workflow_poll_normalization_pending` refusal, and reads `activity_heartbeat_resume` from each activity poll | 3.23.0 |
| Python | every answer; it reads `activity_heartbeat_resume` from each activity poll | 2.21.0 |
| Rust | every answer; it reads `claimed_task_ready_age`, activity lease and workflow memo capabilities from each poll | 4.22.0 |

An answer without the object would make a PHP worker reject a carried poll and
make the others silently lose those capabilities. Each of these SDKs restores
digest strings before its code reads an answer, so it sees full capabilities
either way.

## Measured size

One workflow with one activity, over HTTP against SQLite (#1877): register, an
empty workflow poll, a leased workflow poll, a workflow completion carrying an
activity poll, an activity completion carrying a workflow poll, the final
completion and a worker heartbeat.

| Answer | Without the header | With the held digest |
| --- | ---: | ---: |
| Empty workflow poll | 19,057 B | 157 B |
| Leased workflow poll | 22,704 B | 3,776 B |
| Completion carrying an activity poll | 39,177 B | 1,357 B |
| Activity completion carrying a workflow poll | 45,809 B | 7,945 B |
| Final completion | 19,225 B | 325 B |
| Worker heartbeat | 19,222 B | 317 B |
| Total | 165,194 B | 13,877 B |

With gzip (level 6) the totals are about 38 KB and 3.8 KB. The capabilities
object alone is about 18.9 KB, or about 5.8 KB compressed.
