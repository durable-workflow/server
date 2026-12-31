//! Randomized property and hostile-input tests for the protocol `Value`
//! binary and Avro JSON codecs (Server #1850).
//!
//! Deterministic by default; override `DW_PROP_SEED` or `DW_PROP_CASES` for
//! deeper local runs. Any failure prints the exact seed that reproduces it.

use super::{AvroJsonError, OrderedValue, Value, ValueCodec};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::collections::{BTreeMap, HashSet};

const PAYLOAD_LIMIT: usize = 2 * 1024 * 1024;
const DEFAULT_SEED: u64 = 0x5EED_C0DE_1850_0001;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { DEFAULT_SEED } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn usize(&mut self, bound: usize) -> usize {
        if bound <= 1 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }

    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    fn u8(&mut self) -> u8 {
        (self.next_u64() & 0xff) as u8
    }
}

fn seed(suite_tag: u64) -> u64 {
    let base = std::env::var("DW_PROP_SEED")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_SEED);
    base ^ suite_tag
}

fn cases(default: usize) -> usize {
    std::env::var("DW_PROP_CASES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|count| *count > 0)
        .unwrap_or(default)
}

/// Bit-exact and map-order-exact equality on `OrderedValue` (distinguishes
/// `-0.0` from `+0.0` and requires identical map entry order).
fn exact_eq(left: &OrderedValue, right: &OrderedValue) -> bool {
    match (left, right) {
        (OrderedValue::Null, OrderedValue::Null) => true,
        (OrderedValue::Boolean(a), OrderedValue::Boolean(b)) => a == b,
        (OrderedValue::Long(a), OrderedValue::Long(b)) => a == b,
        (OrderedValue::Double(a), OrderedValue::Double(b)) => a.to_bits() == b.to_bits(),
        (OrderedValue::Bytes(a), OrderedValue::Bytes(b)) => a == b,
        (OrderedValue::String(a), OrderedValue::String(b)) => a == b,
        (OrderedValue::Array(a), OrderedValue::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| exact_eq(x, y))
        }
        (OrderedValue::Map(a), OrderedValue::Map(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|((ka, va), (kb, vb))| ka == kb && exact_eq(va, vb))
        }
        _ => false,
    }
}

fn to_unordered(value: &OrderedValue) -> Value {
    match value {
        OrderedValue::Null => Value::Null,
        OrderedValue::Boolean(b) => Value::Boolean(*b),
        OrderedValue::Long(n) => Value::Long(*n),
        OrderedValue::Double(d) => Value::Double(*d),
        OrderedValue::Bytes(b) => Value::Bytes(b.clone()),
        OrderedValue::String(s) => Value::String(s.clone()),
        OrderedValue::Array(items) => Value::Array(items.iter().map(to_unordered).collect()),
        OrderedValue::Map(entries) => {
            let mut map = BTreeMap::new();
            for (k, v) in entries {
                map.insert(k.clone(), to_unordered(v));
            }
            Value::Map(map)
        }
    }
}

/// Each list and each map is one level.
fn levels(value: &Value) -> usize {
    match value {
        Value::Array(values) => 1 + values.iter().map(levels).max().unwrap_or(0),
        Value::Map(values) => 1 + values.values().map(levels).max().unwrap_or(0),
        _ => 0,
    }
}

fn gen_long(rng: &mut Rng) -> i64 {
    const EDGES: &[i64] = &[
        0,
        1,
        -1,
        63,
        64,
        -64,
        -65,
        127,
        128,
        -128,
        i32::MAX as i64,
        i32::MIN as i64,
        1_i64 << 53,
        (1_i64 << 53) + 1,
        -(1_i64 << 53),
        -(1_i64 << 53) - 1,
        i64::MAX,
        i64::MIN,
    ];
    if rng.usize(3) == 0 {
        EDGES[rng.usize(EDGES.len())]
    } else {
        rng.next_u64() as i64
    }
}

fn gen_finite_double(rng: &mut Rng) -> f64 {
    const EDGES: &[u64] = &[
        0x0000_0000_0000_0000, // +0.0
        0x8000_0000_0000_0000, // -0.0
        0x0000_0000_0000_0001, // smallest positive subnormal
        0x8000_0000_0000_0001, // smallest negative subnormal
        0x0010_0000_0000_0000, // f64::MIN_POSITIVE
        0x3FF0_0000_0000_0000, // 1.0
        0xBFF0_0000_0000_0000, // -1.0
        0x3FB9_9999_9999_999A, // 0.1
        0x4340_0000_0000_0000, // 2^53
        0x7FEF_FFFF_FFFF_FFFF, // f64::MAX
        0xFFEF_FFFF_FFFF_FFFF, // f64::MIN
    ];
    if rng.usize(3) == 0 {
        f64::from_bits(EDGES[rng.usize(EDGES.len())])
    } else {
        loop {
            let candidate = f64::from_bits(rng.next_u64());
            if candidate.is_finite() {
                return candidate;
            }
        }
    }
}

fn gen_string(rng: &mut Rng, max_len: usize) -> String {
    const INTERESTING: &[&str] = &[
        "",
        "a",
        "z",
        "value",
        "\"\\/\n\r\t\u{0000}\u{001f}",
        "héllo",
        "日本語 λ \u{2028}",
        "😀🔥",
        "key-0",
        "key-1",
    ];
    if rng.usize(4) == 0 {
        return INTERESTING[rng.usize(INTERESTING.len())].to_owned();
    }
    const ALPHABET: &[char] = &[
        'a', 'b', 'z', '0', '9', '_', '-', '"', '\\', '\n', '\t', '\u{0000}', '\u{001f}', 'é',
        'λ', '日', '😀',
    ];
    let len = rng.usize(max_len + 1);
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        out.push(ALPHABET[rng.usize(ALPHABET.len())]);
    }
    out
}

fn gen_value(rng: &mut Rng, depth: usize, max_depth: usize, budget: &mut usize) -> OrderedValue {
    if *budget == 0 {
        return OrderedValue::Null;
    }
    *budget -= 1;
    let allow_nested = depth < max_depth && *budget > 0;
    let kind = rng.usize(if allow_nested { 8 } else { 6 });
    match kind {
        0 => OrderedValue::Null,
        1 => OrderedValue::Boolean(rng.bool()),
        2 => OrderedValue::Long(gen_long(rng)),
        3 => OrderedValue::Double(gen_finite_double(rng)),
        4 => {
            let len = rng.usize(48);
            let mut bytes = Vec::with_capacity(len);
            for _ in 0..len {
                bytes.push(rng.u8());
            }
            OrderedValue::Bytes(bytes)
        }
        5 => OrderedValue::String(gen_string(rng, 24)),
        6 => {
            let len = rng.usize(6).min(*budget);
            let mut items = Vec::with_capacity(len);
            for _ in 0..len {
                if *budget == 0 {
                    break;
                }
                items.push(gen_value(rng, depth + 1, max_depth, budget));
            }
            OrderedValue::Array(items)
        }
        _ => {
            let len = rng.usize(6).min(*budget);
            let mut entries = Vec::with_capacity(len);
            let mut seen = HashSet::with_capacity(len);
            for _ in 0..len {
                if *budget == 0 {
                    break;
                }
                let key = gen_string(rng, 10);
                if !seen.insert(key.clone()) {
                    continue;
                }
                let val = gen_value(rng, depth + 1, max_depth, budget);
                entries.push((key, val));
            }
            OrderedValue::Map(entries)
        }
    }
}

fn with_codec_stack<F: FnOnce() + Send + 'static>(f: F) {
    // Deep values get the stack the runtime's own codec threads have
    // (matching `formal_vectors.rs`).
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

/// Every generated `OrderedValue` round-trips bit-for-bit (preserving map key
/// order and `-0.0`) through binary encoding/decoding and through Avro JSON
/// egress → ingress transcoding.
#[test]
fn random_ordered_values_round_trip_through_binary_and_avro_json() {
    with_codec_stack(run_random_ordered_values_round_trip);
}

fn run_random_ordered_values_round_trip() {
    let s = seed(0x1111);
    let mut rng = Rng::new(s);
    let codec = ValueCodec::new().unwrap();
    let total = cases(600);

    for case in 0..total {
        let mut budget = 64;
        let value = gen_value(&mut rng, 0, 12, &mut budget);

        let wire = codec
            .encode_ordered_value(&value)
            .unwrap_or_else(|err| panic!("seed={s} case={case}: encode failed: {err}"));

        let decoded_ordered = codec
            .decode_ordered(&wire)
            .unwrap_or_else(|err| panic!("seed={s} case={case}: decode_ordered failed: {err}"));
        assert!(
            exact_eq(&decoded_ordered, &value),
            "seed={s} case={case}: binary round-trip mismatch\nleft={decoded_ordered:?}\nright={value:?}"
        );

        let reencoded = codec
            .encode_ordered_value(&decoded_ordered)
            .unwrap_or_else(|err| panic!("seed={s} case={case}: reencode failed: {err}"));
        assert_eq!(reencoded, wire, "seed={s} case={case}: non-idempotent binary encode");

        let decoded_unordered = codec
            .decode(&wire)
            .unwrap_or_else(|err| panic!("seed={s} case={case}: decode failed: {err}"));
        assert_eq!(
            decoded_unordered,
            to_unordered(&value),
            "seed={s} case={case}: unordered decode mismatch"
        );
        assert_eq!(
            super::nesting::levels(&STANDARD.decode(&wire).unwrap()[super::HEADER_LEN..]),
            Some(levels(&decoded_unordered)),
            "seed={s} case={case}: levels"
        );

        let avro_json = crate::runtime::test_avro_json_text(&value);
        let transcoded = codec
            .transcode_avro_json(avro_json.as_bytes(), PAYLOAD_LIMIT)
            .unwrap_or_else(|err| {
                panic!("seed={s} case={case}: transcode_avro_json failed: {err} json={avro_json}")
            });
        assert_eq!(
            transcoded, wire,
            "seed={s} case={case}: Avro JSON egress→ingress wire mismatch\njson={avro_json}"
        );
    }
}

/// Long and double values stay disjoint in both binary frames and Avro JSON
/// across random and boundary integers.
#[test]
fn long_and_double_never_collide_on_random_numbers() {
    let s = seed(0x2222);
    let mut rng = Rng::new(s);
    let codec = ValueCodec::new().unwrap();
    let total = cases(500);

    for case in 0..total {
        let n = gen_long(&mut rng);
        let long_val = OrderedValue::Long(n);
        let double_val = OrderedValue::Double(n as f64);

        let long_wire = codec.encode_ordered_value(&long_val).unwrap();
        let double_wire = codec.encode_ordered_value(&double_val).unwrap();
        assert_ne!(long_wire, double_wire, "seed={s} case={case} n={n}: binary collision");

        let long_json = crate::runtime::test_avro_json_text(&long_val);
        let double_json = crate::runtime::test_avro_json_text(&double_val);
        assert_ne!(long_json, double_json, "seed={s} case={case} n={n}: json collision");

        assert_eq!(
            codec.transcode_avro_json(long_json.as_bytes(), PAYLOAD_LIMIT).unwrap(),
            long_wire,
            "seed={s} case={case} n={n}"
        );
        assert_eq!(
            codec.transcode_avro_json(double_json.as_bytes(), PAYLOAD_LIMIT).unwrap(),
            double_wire,
            "seed={s} case={case} n={n}"
        );
    }
}

/// Hostile and mutated binary frames never panic; any frame accepted by
/// `decode_ordered` must also pass `decode` and canonicalize cleanly.
#[test]
fn mutated_and_hostile_binary_frames_never_panic_and_canonicalize() {
    with_codec_stack(run_mutated_binary_frames);
}

fn run_mutated_binary_frames() {
    let s = seed(0x3333);
    let mut rng = Rng::new(s);
    let codec = ValueCodec::new().unwrap();
    let total = cases(2000);

    let mut seeds: Vec<Vec<u8>> = Vec::with_capacity(32);
    for _ in 0..32 {
        let mut budget = 24;
        let v = gen_value(&mut rng, 0, 5, &mut budget);
        let wire = codec.encode_ordered_value(&v).unwrap();
        seeds.push(STANDARD.decode(wire).unwrap());
    }

    for case in 0..total {
        let bytes = match rng.usize(7) {
            0 => {
                // Pure random bytes.
                let len = rng.usize(96);
                (0..len).map(|_| rng.u8()).collect::<Vec<_>>()
            }
            1 => {
                // Single-object header + random payload.
                let mut buf = vec![0xC3, 0x01, 0xE2, 0xA3, 0x3D, 0xFF, 0x55, 0x80, 0x22, 0x37];
                let extra = rng.usize(64);
                for _ in 0..extra {
                    buf.push(rng.u8());
                }
                buf
            }
            2 => {
                // Bit flips in a valid frame.
                let mut buf = seeds[rng.usize(seeds.len())].clone();
                let flips = 1 + rng.usize(4);
                for _ in 0..flips {
                    if !buf.is_empty() {
                        let idx = rng.usize(buf.len());
                        buf[idx] ^= 1 << rng.usize(8);
                    }
                }
                buf
            }
            3 => {
                // Truncation of a valid frame.
                let mut buf = seeds[rng.usize(seeds.len())].clone();
                let new_len = rng.usize(buf.len().max(1));
                buf.truncate(new_len);
                buf
            }
            4 => {
                // Trailing bytes appended to a valid frame.
                let mut buf = seeds[rng.usize(seeds.len())].clone();
                let extra = 1 + rng.usize(8);
                for _ in 0..extra {
                    buf.push(rng.u8());
                }
                buf
            }
            5 => {
                // Non-finite double or bad union tag after valid header.
                let mut buf = vec![0xC3, 0x01, 0xE2, 0xA3, 0x3D, 0xFF, 0x55, 0x80, 0x22, 0x37, 0x06];
                let bad_bits = match rng.usize(3) {
                    0 => f64::NAN.to_bits(),
                    1 => f64::INFINITY.to_bits(),
                    _ => f64::NEG_INFINITY.to_bits(),
                };
                buf.extend_from_slice(&bad_bits.to_le_bytes());
                buf
            }
            _ => {
                // Overlong varint or invalid UTF-8 string.
                let mut buf = vec![0xC3, 0x01, 0xE2, 0xA3, 0x3D, 0xFF, 0x55, 0x80, 0x22, 0x37];
                if rng.bool() {
                    buf.push(0x04); // LongValue
                    buf.extend(std::iter::repeat_n(0x80, 10 + rng.usize(5)));
                    buf.push(0x00);
                } else {
                    buf.extend_from_slice(&[0x0A, 0x04, 0xFF, 0xFE]); // StringValue len=2 invalid UTF-8
                }
                buf
            }
        };

        let b64 = STANDARD.encode(&bytes);
        let unordered = codec.decode(&b64);
        let ordered = codec.decode_ordered(&b64);
        if let Ok(value) = &unordered {
            // A key that comes twice keeps only its last value.
            let walked = super::nesting::levels(&bytes[super::HEADER_LEN..]);
            assert!(walked >= Some(levels(value)), "seed={s} case={case}: {walked:?} levels in {value:?}");
        }

        if let Ok(val) = ordered {
            assert!(
                unordered.is_ok(),
                "seed={s} case={case}: decode_ordered accepted what decode refused"
            );
            let canonical = codec
                .encode_ordered_value(&val)
                .unwrap_or_else(|err| panic!("seed={s} case={case}: canonical encode failed: {err}"));
            let round = codec
                .decode_ordered(&canonical)
                .unwrap_or_else(|err| panic!("seed={s} case={case}: canonical decode failed: {err}"));
            assert!(
                exact_eq(&round, &val),
                "seed={s} case={case}: canonicalized frame changed value"
            );
            assert_eq!(
                codec.encode_ordered_value(&round).unwrap(),
                canonical,
                "seed={s} case={case}: canonical encode not idempotent"
            );
        }
    }
}

/// Hostile and mutated Avro JSON byte slices never panic; any accepted
/// document obeys the input/output byte limits and round-trips canonically.
#[test]
fn mutated_and_hostile_avro_json_never_panics_and_enforces_limits() {
    with_codec_stack(run_hostile_avro_json_property);
}

fn run_hostile_avro_json_property() {
    let s = seed(0x4444);
    let mut rng = Rng::new(s);
    let codec = ValueCodec::new().unwrap();
    let total = cases(2000);

    let mut valid_jsons: Vec<Vec<u8>> = Vec::with_capacity(32);
    for _ in 0..32 {
        let mut budget = 20;
        let v = gen_value(&mut rng, 0, 5, &mut budget);
        valid_jsons.push(
            crate::runtime::test_avro_json_text(&v).into_bytes(),
        );
    }

    for case in 0..total {
        let (input, limit) = match rng.usize(7) {
            0 => {
                // Pure random bytes (including invalid UTF-8).
                let len = rng.usize(128);
                ((0..len).map(|_| rng.u8()).collect::<Vec<_>>(), PAYLOAD_LIMIT)
            }
            1 => {
                // Random byte mutations of a valid Avro JSON document.
                let mut buf = valid_jsons[rng.usize(valid_jsons.len())].clone();
                let edits = 1 + rng.usize(4);
                for _ in 0..edits {
                    if !buf.is_empty() {
                        let idx = rng.usize(buf.len());
                        buf[idx] = rng.u8();
                    }
                }
                (buf, PAYLOAD_LIMIT)
            }
            2 => {
                // Truncation of a valid Avro JSON document.
                let mut buf = valid_jsons[rng.usize(valid_jsons.len())].clone();
                let cut = rng.usize(buf.len().max(1));
                buf.truncate(cut);
                (buf, PAYLOAD_LIMIT)
            }
            3 => {
                // Tight payload limit below or near input/output length.
                let buf = valid_jsons[rng.usize(valid_jsons.len())].clone();
                let lim = rng.usize(buf.len() + 32);
                (buf, lim)
            }
            4 => {
                // Duplicate map key injection.
                let k = gen_string(&mut rng, 6);
                let ks = serde_json::to_string(&k).unwrap();
                let doc = format!(
                    r#"{{"value":{{"durable_workflow.protocol.MapValue":{{"entries":{{{ks}:{{"value":null}},{ks}:{{"value":null}}}}}}}}}}"#
                );
                let bytes = doc.into_bytes();
                assert_eq!(
                    codec.transcode_avro_json(&bytes, PAYLOAD_LIMIT),
                    Err(AvroJsonError::DuplicateMapKey),
                    "seed={s} case={case}: duplicate map key must be refused"
                );
                (bytes, PAYLOAD_LIMIT)
            }
            5 => {
                // Deeply nested array above or near INLINE_V1_MAX_DEPTH (64).
                let depth = 60 + rng.usize(16);
                let mut doc = String::from(r#"{"value":null}"#);
                for _ in 0..depth {
                    doc = format!(r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{doc}]}}}}}}"#);
                }
                let bytes = doc.into_bytes();
                if depth > 64 {
                    assert_eq!(
                        codec.transcode_avro_json(&bytes, PAYLOAD_LIMIT),
                        Err(AvroJsonError::DepthLimit),
                        "seed={s} case={case} depth={depth}: depth > 64 must fail with DepthLimit"
                    );
                }
                (bytes, PAYLOAD_LIMIT)
            }
            _ => {
                // Adversarial number / bytes spellings.
                let sample = match rng.usize(6) {
                    0 => r#"{"value":{"durable_workflow.protocol.LongValue":{"long":01}}}"#,
                    1 => r#"{"value":{"durable_workflow.protocol.LongValue":{"long":1.0}}}"#,
                    2 => r#"{"value":{"durable_workflow.protocol.LongValue":{"long":9223372036854775808}}}"#,
                    3 => r#"{"value":{"durable_workflow.protocol.DoubleValue":{"double":1e999}}}"#,
                    4 => "{\"value\":{\"durable_workflow.protocol.BytesValue\":{\"bytes\":\"\u{0100}\"}}}",
                    _ => r#"{"value":{"durable_workflow.protocol.LongValue":{"long":1}}} trailing"#,
                };
                (sample.as_bytes().to_vec(), PAYLOAD_LIMIT)
            }
        };

        if let Ok(wire) = codec.transcode_avro_json(&input, limit) {
            assert!(
                input.len() <= limit,
                "seed={s} case={case}: accepted input exceeding limit"
            );
            assert!(
                wire.len() <= limit,
                "seed={s} case={case}: produced wire exceeding limit"
            );
            let decoded = codec
                .decode_ordered(&wire)
                .unwrap_or_else(|err| panic!("seed={s} case={case}: decoded wire failed: {err}"));
            assert_eq!(
                codec.encode_ordered_value(&decoded).unwrap(),
                wire,
                "seed={s} case={case}: transcoded frame not canonical"
            );
            let round_json = crate::runtime::test_avro_json_text(&decoded);
            assert_eq!(
                codec
                    .transcode_avro_json(round_json.as_bytes(), PAYLOAD_LIMIT)
                    .unwrap(),
                wire,
                "seed={s} case={case}: transcoded frame failed JSON round-trip"
            );
        }
    }
}
