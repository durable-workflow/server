# Formal verification

The `formal/` directory holds a Lean 4 model of parts of the Server's
protocol, with machine-checked proofs about the model (Server #1840). Lean
checks the model, not the Rust code. The model is executable, so it also
prints conformance vectors, and the Server's own tests must agree with every
vector. That is how a proof about the model constrains the Server.

CI (`.github/workflows/formal.yml`) builds every proof, refuses `sorry`,
`admit`, new axioms and build warnings, and regenerates the vectors and
compares them byte for byte with the checked-in files. The Rust suite in
`shared-server-fixtures.yml` runs the conformance tests
(`src/codec/formal_vectors.rs`).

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

## What the vectors check in the Server

`formal/vectors/codec-value-v1.json`, printed by `lake exe vectors codec`.
The generator refuses to print a vector the model disagrees with.

- **valid**: for each value, its Avro JSON text and its frame. The Server's
  Avro JSON ingress must write exactly that frame, and its ordered binary
  reader and writer must reproduce it.
- **invalid**: frames the model refuses (bad header, trailing bytes,
  truncation, unknown union branch, non-finite double, bad UTF-8, an
  eleven-byte varint). The Server must refuse each one.
- **noncanonical**: frames a reader accepts but the writer never produces
  (a redundant varint byte, a second array block, a repeated map key). The
  Server must read them as the model does and write the canonical frame.

## What is not proven

- **The Rust code itself.** Agreement between the Server and the model rests
  on the vectors, which are examples, not a proof over all inputs.
- **Avro JSON ↔ binary.** Exactness of the conversion (long and double kept
  distinct, canonical map key order, limits checked before conversion) is
  the next part of #1840. The vectors already test the Server's conversion
  on their examples.
- **Decimal text of doubles.** The model does not parse or print decimals.
  Vectors name a decimal text for each double, chosen to denote that bit
  pattern exactly.
- **Size and depth limits.** The Server's payload, depth (64) and value-count
  (16384) limits are not part of the binary model yet.
- **Leases and fences.** That only the current lease holder, with the current
  registration and attempt, can settle or renew, and that an attempt settles
  at most once, is the second part of #1840.
- **Replay determinism, versioning, idempotent receipts and compensation
  order** are planned follow-ons.

## Working on the model

```bash
cd formal
lake build                                        # checks every proof
lake exe vectors codec > vectors/codec-value-v1.json
```

The toolchain is pinned in `formal/lean-toolchain` and installed by
[elan](https://github.com/leanprover/elan). The model uses Lean's core
library only.
