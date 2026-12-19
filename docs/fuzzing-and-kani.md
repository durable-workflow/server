# Fuzzing and Kani bounded proofs

Alongside the Lean 4 protocol models ([formal-verification.md](formal-verification.md))
and the fixed-seed randomized tests (`src/codec/property_tests.rs`,
`tests/execution/property_models.rs`, Server #1850 / #1856), the Server ships
coverage-guided libFuzzer targets and Kani bounded model-checking harnesses on
its pure codec and parser leaf modules (Server #1959).

## Coverage-guided fuzzing (`cargo-fuzz`)

The standalone `fuzz/` crate defines five libFuzzer targets:

| Target | Surface exercised |
| --- | --- |
| `fuzz_avro_binary` | `ValueCodec::{decode, encode, decode_ordered, encode_ordered_value, validate_stored_inline, validate_inline_v1_structure}` plus round-trip and idempotence assertions |
| `fuzz_avro_json` | `ValueCodec::transcode_avro_json` plus payload-limit and canonical binary round-trip assertions |
| `fuzz_protected_envelope` | `ProtectedValue` v1 prefix and streaming structural validation |
| `fuzz_visibility_query` | `visibility_query::parse` panic freedom and determinism (covering multibyte UTF-8 edge cases from #1856) |
| `fuzz_schedule_cron` | `schedule_cron::Cron::parse` panic freedom on arbitrary expressions |

### Running locally

`cargo-fuzz` requires a nightly Rust toolchain on Linux or macOS:

```bash
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz

# Populate fuzz/corpus/<target>/ from formal/vectors/ and regression inputs
python3 fuzz/seed_corpus.py

# Run any target (30 seconds)
cargo +nightly fuzz run fuzz_avro_binary -- -max_total_time=30
cargo +nightly fuzz run fuzz_avro_json -- -max_total_time=30
cargo +nightly fuzz run fuzz_protected_envelope -- -max_total_time=30
cargo +nightly fuzz run fuzz_visibility_query -- -max_total_time=30
cargo +nightly fuzz run fuzz_schedule_cron -- -max_total_time=30
```

## Kani bounded proofs (`cargo kani`)

Six `#[cfg(kani)]` harnesses symbolically check panic freedom, framing bounds,
and canonical round-trip invariants across all bounded inputs:

| Module | Harness | Property |
| --- | --- | --- |
| `src/codec/wire_order.rs` | `write_long_roundtrips_every_i64` | Zig-zag varint encode/decode is exact for all `2^64` `i64` values with length `1..=10` |
| `src/codec/wire_order.rs` | `write_bytes_prefixes_length_and_payload` | Length-prefixed byte framing encodes exact zig-zag length and verbatim payload without panicking |
| `src/codec/protected.rs` | `protected_unsigned_varint_and_length_never_panic` | `unsigned_varint` and `length` never panic or overflow on arbitrary 12-byte slices |
| `src/codec/protected.rs` | `protected_validate_never_panics_on_bounded_frames` | `validate` refuses all arbitrary frames up to 20 bytes without panicking |
| `src/runtime/visibility_query.rs` | `identifier_and_float_literal_never_panic_on_any_utf8` | `identifier` and `float_literal` never panic on any valid UTF-8 byte sequence up to 8 bytes |
| `src/runtime/visibility_query.rs` | `looks_like_query_never_panics_on_any_utf8` | `looks_like_query` never panics on any valid UTF-8 byte sequence up to 6 bytes |

### Running locally

```bash
cargo install --locked kani-verifier
cargo kani setup

cargo kani --lib
```

## CI

`.github/workflows/fuzz-and-kani.yml` runs both a bounded `cargo-fuzz` smoke
pass over all five seeded targets and the Kani proof suite on relevant pull
requests, manual dispatch, and a weekly schedule.
