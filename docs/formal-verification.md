# Formal verification

The `formal/` directory holds a Lean 4 model of parts of the Server's
protocol, with machine-checked proofs about the model (Server #1840). Lean
checks the model, not the Rust code. The model is executable, so it also
prints conformance vectors, and the Server's own tests must agree with every
vector. That is how a proof about the model constrains the Server.

CI (`.github/workflows/formal.yml`) builds every proof, refuses `sorry`,
new axioms and build warnings, and regenerates every vector file and
compares them byte for byte with the checked-in files. `formal/Axioms.lean`
fails the build if a main theorem depends on anything beyond Lean's kernel
and its three standard axioms (`propext`, `Classical.choice`, `Quot.sound`),
so no proof trusts native code evaluation. The Rust suite in
`shared-server-fixtures.yml` runs the conformance tests:
- `src/codec/formal_vectors.rs`;
- the egress test in `src/runtime/avro_json_egress.rs`;
- `tests/execution/formal_leases.rs`, `formal_lease_extended.rs`,
  `formal_history.rs`, `formal_receipts.rs` and `formal_versioning.rs`.

Each runs on every database the Server supports.

## What is proven

### The `Value` binary codec

Model: `formal/DurableWorkflow/Codec/`. The value type covers the
`durable_workflow.protocol.Value` schema: null, boolean, long (64-bit),
double (its bit pattern), bytes, string, array and map, with map entries in
wire order.

- **Round trip.** For every well-formed value `v`,
  `decode (encode v) = some v` (`decode_encode` in `RoundTrip.lean`).
  Well-formed means: doubles are finite, lengths fit in an Avro long, and a
  map has no repeated key. Map entry order survives.
- **Framing.** `encode` writes the single-object marker `C3 01`, the
  schema fingerprint `e2a33dff55802237` and one datum. `decode` refuses a
  wrong header and any byte after the datum.
- **Pieces, each proved separately** (`Primitives.lean`): zig-zag
  encoding of a long, varints, block counts, length-prefixed bytes, strict
  UTF-8 strings and 8-byte little-endian doubles each read back exactly what
  was written, and leave the bytes after them untouched.
- **Reading is total.** The reader is a terminating function with an explicit
  nesting budget, so a hostile frame yields a value or a refusal, never a
  loop.

### Avro JSON ↔ binary (#1598)

Model: `AvroJson.lean`, proofs in `AvroJsonProofs.lean` and
`Transcode.lean`. `readJson` follows the Server's Avro JSON reader
(`src/codec/avro_json.rs`) check for check and in the same order: the depth
limit, then the value budget, then the shape, member by member.

- **Round trip.** A well-formed value at most 64 levels deep with at most
  16384 values reads back from its Avro JSON as itself (`readJson_toJson`).
- **Exact both ways.**
  - `json_binary_json`: the frame ingress stores decodes to the value the
    document held, and that value's Avro JSON transcodes to the same frame.
  - `binary_json_binary`: a stored frame's Avro JSON transcodes to the
    writer's frame for its value: the same frame when it was canonical, and
    a frame that decodes to the same value otherwise.
- **Long and double stay distinct.** A long and a finite double never share
  a frame or an Avro JSON document, whatever their numbers
  (`long_ne_double`, `toJson_long_ne_double`). A long is read only from
  `-?(0|[1-9][0-9]*)` in the signed 64-bit range, and printing then reading
  any long gives it back (`parseLong_longText`).
- **Map member order.** Since Server #1794 the canonical order is the
  writer's: members keep their order from JSON to binary and back, and a
  repeated key is refused. (The v1 fixtures' sorted key order is retired.)
- **Limits are enforced before conversion** (`transcode_inputSize`,
  `transcode_limits`). Oversized input is refused before it is read. Any
  frame that comes out fits the output limit and holds a well-formed value
  within the depth and value limits. Nothing over a limit reaches the
  binary writer.
- **Bytes.** Bytes map to code points 0 through 255 and back exactly
  (`textBytes_bytesText`).

### Leases and fences

Model: `formal/DurableWorkflow/Lease/`. It is an abstract state machine of
how the Server hands out workflow and activity tasks and who may act on
them. Each request is one step, as the Server serializes every lease request
under its transition lock. It covers:
- registration and re-registration (token rotation);
- polls, including provisional activity delivery;
- admit and release;
- heartbeat;
- complete and fail, with or without retry;
- lease expiry and the repair loop;
- the run being cancelled (directly or cooperatively), or closed another way
  (completed, failed or terminated), including the abandon cancellation
  policy (Server #971).

Proven (`Safety.lean`):

- **Only the current holder acts** (`only_holder_acts`). An admit,
  release, heartbeat, complete or fail that is not refused was made by the
  lease's current owner, with the current attempt, before the lease expired.
  It carried that owner's current registration token or, for an admitted
  activity attempt, the token that claimed it. A visible owner name or
  attempt is never enough. These are the facts that GHSA-jf6c and GHSA-mp5g
  showed missing.
- **Settling and renewing need admission** (`settles_need_admission`). A
  provisional delivery can only be admitted or released.
- **An attempt settles at most once** (`at_most_once`). In any sequence of
  requests from any reachable state, no attempt of any task is settled
  twice.
- **Stale requests never settle or renew.**
  - `rotated_token_refused`: a request whose token isn't its worker's current
    one is refused, unless it names the live activity attempt that token
    claimed (`Claimed`): that task, owner and attempt, admitted, with its lease
    and run still open. `rotated_token_refused_unless_activity` spells out
    that it never acts on a workflow task or an unadmitted delivery.
  - `stale_attempt_refused`: so is a request naming an attempt other than
    the live lease's.
  - `expired_lease_refused`: so is any request against an expired lease.
- **A live activity attempt survives a registration**
  (`claimed_attempt_survives_registration`, Server #2033). After its worker
  registers again, the attempt can still be completed with the token that
  claimed it, and with the new one. The process may be running it.
- **The retry policy bounds the attempts**
  (`spent_attempt_never_redelivered`). Once the only attempt an activity may
  make has started, nothing delivers the activity again: not a lost lease,
  and not its worker registering again.
- **Refusals change nothing** (`refusal_changes_nothing`).
- **A strict Avro JSON worker never receives binary**
  (`strict_worker_never_gets_binary`). It is delivered only tasks whose
  payload Avro JSON can carry, in Avro JSON.
- **A closed run fences its leases.**
  - `closed_run_refuses`: once the run is completed, failed, terminated or
    cancelled directly, every lease request on its tasks is refused,
    abandoned activities included.
  - `cancelled_run_refuses_unless_abandoned`: once the run is cancelled
    cooperatively, every lease request is refused except on an activity
    with abandon authority. That activity still passes only the ordinary
    fence, so only its current holder acts, and `at_most_once` still holds.
  - `closed_run_delivers_nothing`: a poll delivers nothing from a run that no
    longer allows the task. An unclaimed abandoned activity stays pollable
    after a cooperative cancel.
  - `run_stays_closed`, `closed_run_never_settles`,
    `cancelled_run_never_settles_unabandoned`: once a run leaves `open`, it
    never reopens across any sequence of requests; a closed or directly
    cancelled run never settles another attempt, and a cooperatively
    cancelled run never settles a task without abandon authority.
  - `provisional_delivery_requires_open_unstarted`,
    `provisional_actions_need_an_allowing_run`: provisional activity delivery
    requires an open run and an unstarted (`pending`) activity execution —
    polling an abandoned activity after cooperative cancellation delivers an
    admitted lease directly. `admit` and `release` are refused once the run no
    longer allows the task; an abandoned activity that was delivered before the
    cooperative cancel can still start or go back to its queue.

The vectors (`formal/vectors/lease-v1.json`, printed by
`lake exe vectors lease`) are 39 scenarios, each driving one workflow task
or one activity task through named workers. They include:
- another worker settling;
- a visible owner name paired with another worker's token;
- a wrong attempt;
- re-registration: a started activity completed, failed and heartbeated with
  the old token, the new one and both in turn; the same after its lease ended,
  with and without a retry policy; an uninvolved token; repeated
  registrations; and a delivery that was never admitted;
- expiry and repair, with and without a retry policy;
- a failed attempt;
- admission and release;
- a directly cancelled, cooperatively cancelled or terminated run, with and
  without an abandoned activity (leased, unclaimed, or provisionally delivered).

The model computes every step's outcome. `tests/execution/formal_leases.rs`
performs each step over the Server's worker HTTP API and checks the
Server's answer at every step: registered, delivered with that attempt,
accepted, or refused.

### Keyed command receipts

Model: `formal/DurableWorkflow/Receipts/`. A caller can send a signal or an
update with a `request_id`, a key that makes the request safe to retry
(#934). The Server reserves the key on the workflow instance when it accepts
the command, and records the command's intent: its name, its arguments and
any explicit run target. A request with a reserved key is answered from that
receipt, before any run gate. Only an accepted command reserves its key: a
signal to a closed run records its rejection without the key.

Proven (`Safety.lean`):

- **A key holds one command of a type.** Every receipt is the one its key
  looks up (`Inv`, kept by `inv_step`).
- **A retry returns the original command** (`retry_returns_receipt`). The
  retry carries the same key and the same intent. It gets the original
  command and changes nothing, in any later state of the instance,
  including after the run closes or continues as new.
- **Another intent is a conflict** (`different_intent_conflicts`). A
  different name, different arguments or a different target under the key
  is answered with a conflict naming the original command, and changes
  nothing.
- **Receipts are never dropped** (`receipts_kept`).
- **A key admits at most one command** (`at_most_one_admission`). Across
  any sequence of requests, a key admits at most one command of a type, and
  none once it is reserved.

The vectors (`formal/vectors/receipts-v1.json`, printed by
`lake exe vectors receipts`) are 4 scenarios that send keyed and unkeyed
signals before and after the run closes or continues as new, some aimed at
an explicit run. `tests/execution/formal_receipts.rs` sends each signal to
the Server. It checks the outcome at every step: accepted, retained,
conflict, historical run or rejected. It also checks that every retained or
conflicting answer names the command the model says it does.

### Versioning: staged workflow patches

Model: `formal/DurableWorkflow/Versioning/`. A workflow change is rolled
out per task queue in two steps:
1. An operator stages its change id. Runs that reach the change record
   version `-1`, the old code path.
2. The operator activates it. Runs then record version `1`.

A workflow task claim freezes the queue's patch states, and the Server
checks every staged version marker against them.

Proven (`Safety.lean`):

- **Activation waits for every worker** (`activation_needs_ready`). A change
  is activated only while the queue has live workflow workers and every one
  of them declares it.
- **The new path needs everyone** (`new_path_needs_everyone`). A run
  records version `1` only when the change was active at the turn's claim,
  and is still active and ready when the marker is written. So every live
  worker can replay the new path.
- **Delivery is replayable** (`delivered_replayable`). A run's task is
  delivered only to a worker that declares every staged change the run has
  recorded.
- **One marker per change** (`markers_unique`, `inv_step`). A run records at
  most one marker per change, with version `-1` or `1`.

The vectors (`formal/vectors/versioning-v1.json`, printed by
`lake exe vectors versioning`) are 7 scenarios covering:
- activation before and after readiness;
- old-path and new-path markers;
- a rollout that changes after the claim;
- a cohort that turns unready before the write;
- a worker that cannot replay a run;
- a marker from a worker that does not hold the task;
- a change that was never staged.

`tests/execution/formal_versioning.rs` performs each step against a Server
with workflow turns negotiated and checks the outcome at every step.

### Saga compensation order

Model: `formal/DurableWorkflow/Compensation/`. Each SDK's saga helper
registers a compensation after its forward step succeeds, and on failure
runs the compensations in reverse registration order. By default it stops at
the first compensation that fails. Go's `ContinueOnError` runs the rest
instead.

Proven (`Safety.lean`):

- **Reverse order, nothing skipped** (`unwind_prefix`,
  `compensate_reverse`). The compensations that run are a prefix of the
  reverse registration order.
- **Everything runs unless a failure stops it** (`unwind_all`). This holds
  with no failure, or with `ContinueOnError`.
- **The first failure stops the unwind** (`unwind_stops`). By default it is
  the only failure reported and the last compensation run.
- **Failures are reported as they ran** (`unwind_failed`). The reported
  failures are exactly the compensations that ran and failed, in the order
  they ran.
- **A saga compensates once** (`compensate_once`, `add_after_compensate`).
  A second compensation runs nothing and returns the first result, and a
  late registration is refused.

The vectors (`formal/vectors/compensation-v1.json`, printed by
`lake exe vectors compensation`) are 7 scenarios. They target the SDKs, not
the Server. Each SDK replays them against its saga helper in its own tests,
from a copy of the file:
- Go: `workflow/saga_formal_test.go`;
- PHP: `tests/FormalCompensationTest.php`;
- Python: `tests/test_formal_compensation.py`;
- Rust: `src/tests/formal_compensation.rs`.

Only Go has `ContinueOnError`, so the others skip that scenario. Rust's
`Saga::compensate` takes the saga by value, so a second compensation or a
late registration does not compile.

## What the vectors check in the Server

`formal/vectors/codec-value-v1.json`, printed by `lake exe vectors codec`.
The generator refuses to print a vector the model disagrees with.

- **valid**: for each value, its Avro JSON text and its frame. The Server's
  Avro JSON ingress must write exactly that frame, its ordered binary
  reader and writer must reproduce it, and its egress must write that Avro
  JSON for the frame.
- **invalid**: frames the model refuses (bad header, trailing bytes after
  scalars/containers or concatenated frames, truncation, unknown union
  branch, non-finite double including NaN and ±Infinity, bad/truncated
  UTF-8, an eleven-byte varint). The Server must refuse each one.
- **base64_strict_invalid**: non-canonical or malformed RFC 4648 base64
  spellings (non-zero padding bits, whitespace, missing/extra padding,
  URL-safe alphabet, invalid characters) refused by `decodeBase64` in the
  model and by strict RFC 4648 decoding (`STANDARD`) in Rust tests, aligned
  with `durable-workflow/.github#822` and `#824`.
- **noncanonical**: frames a reader accepts but the writer never produces
  (a redundant varint byte, a second array block, a repeated map key). The
  Server must read them as the model does and write the canonical frame.
- **avro_json_ingress**: Avro JSON the writer never produces but the
  reader accepts, such as `-0` for a long, `1e0` for a double, or members
  out of key order. The Server must store the model's frame.
- **avro_json_invalid**: Avro JSON the model refuses, with the payload limit
  and the model's error. The Server must refuse with the same error. Where
  a document has two faults, this includes which one is reported first.

## What is not proven

- **The Rust code itself.** Agreement between the Server and the model rests
  on the vectors, which are examples, not a proof over all inputs.
- **JSON text syntax.** The model starts from a parsed JSON tree. Whitespace,
  escapes and the UTF-8 of the text are serde_json's job in the Server.
- **Decimal text of doubles.** The model does not parse or print decimals.
  The Avro JSON theorems assume that printing a finite double and reading it
  back is exact (`DoubleSyntax.Exact`), which serde_json's
  `float_roundtrip` provides. Vectors name a decimal text for each double,
  and the generator checks each one.
- **Strings of 2^63 bytes or more.** The JSON theorems assume none, far
  above any payload limit.
- **The binary limits.** The binary reader's own depth and value limits
  (`src/codec/validation.rs`) are not modelled. The binary model's reader
  has only a nesting budget.
- **The value-count limit in the vectors.** It is proven, but no vector
  exercises it, because a document of 16385 values is a quarter of a
  megabyte. The Server's own tests cover it.
- **How faithful the lease models are.** `formal/DurableWorkflow/Lease/Model.lean`
  abstracts the Server's tables into one task status per task and the
  scenario's tasks into one run. `formal/DurableWorkflow/Lease/Extended.lean`
  and `formal/DurableWorkflow/History/Model.lean` (Server #1958) extend
  coverage to:
  - the multi-step cooperative cancellation handshake (`running` →
    `cancelRequested` → `cancelDelivered` → `cooperativelyCancelled` vs
    `cleanupTimedOut` / `closedDirect`), proving abandon authority requires
    delivery (`abandon_requires_delivered_cancel`);
  - provisional delivery offers, worker sessions (single-owner fencing,
    per-worker limits, permanent closure `closed_session_never_reopens`,
    deregistration orphaning), extended task kinds (`localActivity`,
    `query`, `updateValidation`), and background `sweep` passes;
  - history-sequence monotonicity (`history_strictly_monotone`),
    at-most-one terminal event (`at_most_one_terminal_event`), single
    selection winner (`selection_single_winner`), and claim-cut fencing for
    signals behind a resolved selection (`signal_behind_selection_fenced`,
    Server #1875) and updates behind a resolved wait
    (`update_behind_wake_fenced`, Server #1811).

  An executable trace checker (`formal/TraceCheck.lean`, built as
  `lake exe trace_check`) replays transition logs emitted by
  `scripts/perf/soak_chaos.py --trace-name`—covering audited run histories
  (`run`/`event`), keyed signal and update receipt probes (`Receipts.step`),
  and workflow/activity lease lifecycles (`Lease.step`)—directly against the
  compiled Lean invariants and step functions in `.github/workflows/soak-chaos.yml`
  (with `--require-all-models`) and `.github/workflows/formal.yml`.

  The lease vectors compare outcome classes, not the Server's reason codes.
  The vectors have twice caught the model drifting from the Server:
  re-registration takes back the workflow tasks the replaced process held,
  and a direct `/cancel` grants no abandon authority (only
  a delivered cooperative cancellation does). The model now matches both.
- **How faithful the receipt model is.** It abstracts the instance to its
  current run and whether that run is open. It does not model:
  - receipts written before intent digests (the Server's unverified
    legacy receipts);
  - bridge identities;
  - signal-with-start;
  - argument and contract validation, which reject without reserving.

  The vectors send signals only. Updates share the same key rules in the
  Server, but the replay does not exercise them.
- **How faithful the versioning model is.** It covers one run on one
  queue. It does not model:
  - a worker's release of a task whose patch it cannot replay;
  - an open turn retained by another writer;
  - query and update-validation replay.

  The replay test cannot tell an empty poll from a withheld task, so it
  compares them as one class. Replay determinism of workflow code itself
  belongs to the SDKs, not the Server, and is not proven.
- **Strict Avro JSON in the vectors.** The rule is proven. The Server's own
  test (`tests/execution/avro_json_strict_activity_workers.rs`) checks the
  decline path, and the lease vectors do not exercise it.
- **The SDK copies of the compensation vectors.** Each SDK checks in a
  copy, which must be updated by hand when the model changes. The model
  follows Go and PHP: a second compensation returns the first result.
  Python's helper raises `RuntimeError` instead. It still runs nothing a
  second time, and that is what its test holds it to.
- **SDK-side replay determinism of workflow code** is not modelled.

## Working on the model

```bash
cd formal
lake build                                        # checks every proof
lake exe vectors codec > vectors/codec-value-v1.json
lake exe vectors lease > vectors/lease-v1.json
lake exe vectors lease-extended > vectors/lease-extended-v1.json
lake exe vectors history > vectors/history-v1.json
lake exe vectors receipts > vectors/receipts-v1.json
lake exe vectors versioning > vectors/versioning-v1.json
lake exe vectors compensation > vectors/compensation-v1.json
lake exe trace_check traces/soak-sample.trace     # verifies soak trace against Lean models
python3 scripts/check_mutations.py                # verifies spec & vector mutations fail
```

`lake build` also builds `Axioms.lean`, which lists the main theorems and
the axioms each may use. `scripts/check_mutations.py` runs targeted codec
and lease mutations in an isolated copy of `formal/` and requires every
mutant to be killed by `lake build` or by conformance vector generation;
`.github/workflows/formal.yml` runs it on every formal-model PR.

The toolchain is pinned in `formal/lean-toolchain` and installed by
[elan](https://github.com/leanprover/elan). The model uses Lean's core
library only.
