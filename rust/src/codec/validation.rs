//! Validate an external datum through Apache's schema traversal without
//! constructing decoded arrays/maps. Scalar allocations remain library-owned.
use super::{CodecError, ValueCodec};
use base64::{
    alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
    read::DecoderReader,
};
use serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
};
use std::{
    fmt,
    io::{self, BufRead, BufReader, Read},
};

struct Validated;
struct Key;

/// Version-1 inline Value structure limits: the deepest Value at depth 64 with
/// the root at depth 0, and 16,384 logical Values including the root.
const INLINE_V1_MAX_DEPTH: usize = 64;
const INLINE_V1_MAX_VALUES: usize = 16384;

// Operator inspection has a smaller input/CPU envelope than runtime payload
// transport. Apache still owns framing and schema traversal; this seed only
// bounds visits and stack depth, without retaining or rewriting user values.
struct InlineValidated;
struct InlineSeed<'a> {
    remaining: &'a mut usize,
    depth: usize,
}

impl<'de> Deserialize<'de> for InlineValidated {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut remaining = 16384;
        InlineSeed {
            remaining: &mut remaining,
            depth: 0,
        }
        .deserialize(deserializer)?;
        Ok(Self)
    }
}

impl<'de> DeserializeSeed<'de> for InlineSeed<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        if self.depth > 64 || *self.remaining == 0 {
            return Err(de::Error::custom("stored_inline_payload_traversal_limit"));
        }
        *self.remaining -= 1;
        deserializer.deserialize_ignored_any(self)
    }
}

impl<'de> Visitor<'de> for InlineSeed<'_> {
    type Value = ();
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a bounded finite Avro Value")
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: de::Error>(self, value: f64) -> Result<(), E> {
        if value.is_finite() {
            Ok(())
        } else {
            Err(E::custom("non_finite_float"))
        }
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_string<E: de::Error>(self, _: String) -> Result<(), E> {
        Ok(())
    }
    fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<(), E> {
        Ok(())
    }
    fn visit_byte_buf<E: de::Error>(self, _: Vec<u8>) -> Result<(), E> {
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<(), A::Error> {
        while values
            .next_element_seed(InlineSeed {
                remaining: self.remaining,
                depth: self.depth + 1,
            })?
            .is_some()
        {}
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut values: A) -> Result<(), A::Error> {
        while values.next_key::<Key>()?.is_some() {
            values.next_value_seed(InlineSeed {
                remaining: self.remaining,
                depth: self.depth + 1,
            })?;
        }
        Ok(())
    }
}

/// Structural limits counted over logical Values of the fixed Value schema:
/// the root and each array element or map value is one Value, an array or map
/// counts as one Value itself, map keys count nothing, and the root is at depth
/// zero. Apache presents each logical Value as the `Value` record, its union
/// branch record and that record's field; those wrappers are one Value, not
/// three, and do not add depth.
struct LogicalValueLimits<const MAX_DEPTH: usize, const MAX_VALUES: usize>;

/// Where a serde callback sits inside one logical Value.
#[derive(Clone, Copy)]
enum Position {
    /// The `Value` record: one logical Value.
    Value,
    /// The `value` union: null, or a one-field branch record.
    Branch,
    /// The branch record's field: a scalar, `items` or `entries`.
    Field,
}

struct LogicalSeed<'a> {
    remaining: &'a mut usize,
    depth: usize,
    max_depth: usize,
    position: Position,
}

impl LogicalSeed<'_> {
    fn at(&mut self, position: Position, depth: usize) -> LogicalSeed<'_> {
        LogicalSeed {
            remaining: self.remaining,
            depth,
            max_depth: self.max_depth,
            position,
        }
    }
}

impl<'de, const MAX_DEPTH: usize, const MAX_VALUES: usize> Deserialize<'de>
    for LogicalValueLimits<MAX_DEPTH, MAX_VALUES>
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut remaining = MAX_VALUES;
        LogicalSeed {
            remaining: &mut remaining,
            depth: 0,
            max_depth: MAX_DEPTH,
            position: Position::Value,
        }
        .deserialize(deserializer)?;
        Ok(Self)
    }
}

impl<'de> DeserializeSeed<'de> for LogicalSeed<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        if matches!(self.position, Position::Value) {
            if self.depth > self.max_depth || *self.remaining == 0 {
                return Err(de::Error::custom("inline_value_structure_limit"));
            }
            *self.remaining -= 1;
        }
        deserializer.deserialize_ignored_any(self)
    }
}

impl<'de> Visitor<'de> for LogicalSeed<'_> {
    type Value = ();
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a bounded finite Avro Value")
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: de::Error>(self, value: f64) -> Result<(), E> {
        if value.is_finite() {
            Ok(())
        } else {
            Err(E::custom("non_finite_float"))
        }
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_string<E: de::Error>(self, _: String) -> Result<(), E> {
        Ok(())
    }
    fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<(), E> {
        Ok(())
    }
    fn visit_byte_buf<E: de::Error>(self, _: Vec<u8>) -> Result<(), E> {
        Ok(())
    }
    /// Only an `items` field is a sequence; each element is a child Value.
    fn visit_seq<A: SeqAccess<'de>>(mut self, mut values: A) -> Result<(), A::Error> {
        let depth = self.depth + 1;
        while values
            .next_element_seed(self.at(Position::Value, depth))?
            .is_some()
        {}
        Ok(())
    }
    /// A `Value` record holds its union and a branch record its field, at the
    /// same logical Value; an `entries` map value is a child Value.
    fn visit_map<A: MapAccess<'de>>(mut self, mut values: A) -> Result<(), A::Error> {
        let (position, depth) = match self.position {
            Position::Value => (Position::Branch, self.depth),
            Position::Branch => (Position::Field, self.depth),
            Position::Field => (Position::Value, self.depth + 1),
        };
        while values.next_key::<Key>()?.is_some() {
            values.next_value_seed(self.at(position, depth))?;
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Identifier;
        impl<'de> Visitor<'de> for Identifier {
            type Value = Key;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an Avro field or map key")
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Key, E> {
                Ok(Key)
            }
            fn visit_string<E: de::Error>(self, _: String) -> Result<Key, E> {
                Ok(Key)
            }
        }
        deserializer.deserialize_any(Identifier)
    }
}

impl<'de> Deserialize<'de> for Validated {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Validate;
        impl<'de> Visitor<'de> for Validate {
            type Value = Validated;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a complete finite Avro Value")
            }
            fn visit_unit<E: de::Error>(self) -> Result<Validated, E> {
                Ok(Validated)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Validated, E> {
                Ok(Validated)
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Validated, E> {
                Ok(Validated)
            }
            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Validated, E> {
                if value.is_finite() {
                    Ok(Validated)
                } else {
                    Err(E::custom("non_finite_float"))
                }
            }
            fn visit_string<E: de::Error>(self, _: String) -> Result<Validated, E> {
                Ok(Validated)
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Validated, E> {
                Ok(Validated)
            }
            fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<Validated, E> {
                Ok(Validated)
            }
            fn visit_byte_buf<E: de::Error>(self, _: Vec<u8>) -> Result<Validated, E> {
                Ok(Validated)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<Validated, A::Error> {
                while values.next_element::<Validated>()?.is_some() {}
                Ok(Validated)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut values: A) -> Result<Validated, A::Error> {
                while values.next_entry::<Key, Validated>()?.is_some() {}
                Ok(Validated)
            }
        }
        deserializer.deserialize_ignored_any(Validate)
    }
}

struct WhitespaceReader<R: Read>(BufReader<R>);
impl<R: Read> Read for WhitespaceReader<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let mut count = 0;
        while count < output.len() {
            let input = self.0.fill_buf()?;
            if input.is_empty() {
                break;
            }
            let mut consumed = 0;
            for byte in input {
                consumed += 1;
                if !b"\r\n\t ".contains(byte) {
                    output[count] = *byte;
                    count += 1;
                    if count == output.len() {
                        break;
                    }
                }
            }
            self.0.consume(consumed);
        }
        Ok(count)
    }
}

impl ValueCodec {
    /// Inspect one stored inline frame without constructing arrays/maps. The
    /// standalone upgrade command sets Apache's allocation ceiling before use.
    pub fn validate_stored_inline(&self, blob: &str) -> Result<(), CodecError> {
        use super::CompleteInput;
        use base64::{Engine, engine::general_purpose::STANDARD};
        if blob.len() > 65536 {
            return Err(CodecError::InvalidValue);
        }
        let bytes = STANDARD.decode(blob)?;
        let mut input = CompleteInput {
            remaining: bytes.as_slice(),
            truncated: false,
        };
        let result = self.reader.read_deser::<InlineValidated>(&mut input);
        if input.truncated {
            return Err(CodecError::Truncated);
        }
        result?;
        if !input.remaining.is_empty() {
            return Err(CodecError::TrailingBytes);
        }
        Ok(())
    }

    /// Validate one complete inline Value frame, decoded as [`ValueCodec::decode`]
    /// decodes it, against version-1 structure limits counted over logical
    /// Values (`LogicalValueLimits`), without constructing arrays/maps. The
    /// caller bounds the encoded size first.
    pub fn validate_inline_v1_structure(&self, blob: &str) -> Result<(), CodecError> {
        self.validate_inline_logical::<{ INLINE_V1_MAX_DEPTH }, { INLINE_V1_MAX_VALUES }>(blob)
    }

    fn validate_inline_logical<const MAX_DEPTH: usize, const MAX_VALUES: usize>(
        &self,
        blob: &str,
    ) -> Result<(), CodecError> {
        use super::CompleteInput;
        let bytes = super::php_base64(blob)?;
        let mut input = CompleteInput {
            remaining: bytes.as_slice(),
            truncated: false,
        };
        let result = self
            .reader
            .read_deser::<LogicalValueLimits<MAX_DEPTH, MAX_VALUES>>(&mut input);
        if input.truncated {
            return Err(CodecError::Truncated);
        }
        result?;
        if !input.remaining.is_empty() {
            return Err(CodecError::TrailingBytes);
        }
        Ok(())
    }

    /// The external PHP boundary permits whitespace, omitted padding and
    /// noncanonical padding bits. Integrity measures original encoded bytes;
    /// this adapter never rewrites the stored object or its reference hash.
    pub fn validate_external(&self, source: impl Read) -> Result<(), CodecError> {
        let engine = GeneralPurpose::new(
            &alphabet::STANDARD,
            GeneralPurposeConfig::new()
                .with_decode_padding_mode(DecodePaddingMode::Indifferent)
                .with_decode_allow_trailing_bits(true),
        );
        let source = WhitespaceReader(BufReader::with_capacity(8192, source));
        let mut decoded = DecoderReader::new(source, &engine);
        self.reader.read_deser::<Validated>(&mut decoded)?;
        let mut trailing = [0_u8; 1];
        match decoded.read(&mut trailing) {
            Ok(0) => Ok(()),
            Ok(_) => Err(CodecError::TrailingBytes),
            Err(_) => Err(CodecError::InvalidValue),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Value;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::collections::BTreeMap;

    #[test]
    fn stored_inline_validation_preserves_all_value_branches_without_materializing_collections() {
        let codec = ValueCodec::new().unwrap();
        for value in [
            Value::Null,
            Value::Boolean(false),
            Value::Long(9007199254740993),
            Value::Double(-0.0),
            Value::Bytes(b"O:6:\"Sample\":0:{}".to_vec()),
            Value::String("日本語 λ".into()),
            Value::Array(vec![Value::Null]),
            Value::Map(BTreeMap::from([("0".into(), Value::Long(i64::MIN))])),
        ] {
            let blob = codec.encode(&value).unwrap();
            let original = blob.clone();
            codec.validate_stored_inline(&blob).unwrap();
            assert_eq!(blob, original);
            assert_eq!(codec.decode(&blob).unwrap(), value);
        }
    }

    #[test]
    fn stored_inline_validation_refuses_corrupt_deep_and_excessive_values() {
        let codec = ValueCodec::new().unwrap();
        let bytes = STANDARD
            .decode(codec.encode(&Value::Long(7)).unwrap())
            .unwrap();
        for length in 0..bytes.len() {
            assert!(
                codec
                    .validate_stored_inline(&STANDARD.encode(&bytes[..length]))
                    .is_err()
            );
        }
        let mut trailing = bytes;
        trailing.push(0);
        assert!(
            codec
                .validate_stored_inline(&STANDARD.encode(trailing))
                .is_err()
        );
        assert!(codec.validate_stored_inline("invalid!").is_err());
        // Fixture encoding is a separate existing recursive path. Give that
        // producer stack space; validation still runs on the ordinary test
        // thread, against the unchanged hundred-level encoded original.
        let deep = std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                let codec = ValueCodec::new().unwrap();
                let mut deep = Value::Null;
                for _ in 0..100 {
                    deep = Value::Array(vec![deep]);
                }
                codec.encode(&deep).unwrap()
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(codec.validate_stored_inline(&deep).is_err());
        let wide = codec
            .encode(&Value::Array(vec![Value::Null; 20000]))
            .unwrap();
        assert!(wide.len() < 65536);
        assert!(codec.validate_stored_inline(&wide).is_err());
        assert!(codec.validate_stored_inline(&"A".repeat(65537)).is_err());
    }

    #[test]
    fn inline_v1_structure_counts_logical_values_without_wrappers_or_keys() {
        let codec = ValueCodec::new().unwrap();
        for value in [
            Value::Null,
            Value::Boolean(true),
            Value::Long(i64::MIN),
            Value::Double(-0.0),
            Value::Bytes(vec![0, 255]),
            Value::String("日本語 λ".into()),
            Value::Map(BTreeMap::from([("key".into(), Value::Array(vec![]))])),
        ] {
            codec
                .validate_inline_v1_structure(&codec.encode(&value).unwrap())
                .unwrap();
        }
        // The root array plus 16,383 elements is exactly 16,384 Values.
        let at_limit = codec
            .encode(&Value::Array(vec![Value::Null; 16383]))
            .unwrap();
        codec.validate_inline_v1_structure(&at_limit).unwrap();
        assert!(codec.validate_stored_inline(&at_limit).is_err());
        let above = codec
            .encode(&Value::Array(vec![Value::Null; 16384]))
            .unwrap();
        assert!(codec.validate_inline_v1_structure(&above).is_err());
        // Map keys do not count: 16,383 map values under one root fit.
        let keyed = codec
            .encode(&Value::Map(
                (0..16383)
                    .map(|key| (key.to_string(), Value::Null))
                    .collect(),
            ))
            .unwrap();
        codec.validate_inline_v1_structure(&keyed).unwrap();
        // The recursive fixture encoder gets its own stack, as above.
        let nest = |levels: usize| {
            std::thread::Builder::new()
                .stack_size(8 * 1024 * 1024)
                .spawn(move || {
                    let mut value = Value::Null;
                    for _ in 0..levels {
                        value = Value::Array(vec![value]);
                    }
                    ValueCodec::new().unwrap().encode(&value).unwrap()
                })
                .unwrap()
                .join()
                .unwrap()
        };
        codec.validate_inline_v1_structure(&nest(64)).unwrap();
        assert!(codec.validate_inline_v1_structure(&nest(65)).is_err());
        for corrupt in [
            "invalid!".to_owned(),
            at_limit[..at_limit.len() - 4].to_owned(),
            STANDARD.encode([STANDARD.decode(&at_limit).unwrap(), vec![0]].concat()),
        ] {
            assert!(codec.validate_inline_v1_structure(&corrupt).is_err());
        }
    }

    #[test]
    fn schema_traversal_validates_nested_types_and_external_base64_without_collections() {
        let codec = ValueCodec::new().unwrap();
        let values = Value::Array(vec![
            Value::Null,
            Value::Boolean(false),
            Value::Long(i64::MAX),
            Value::Double(-0.0),
            Value::Bytes(vec![0, 255]),
            Value::String("rangeλ".into()),
            Value::Map(BTreeMap::from([("0".into(), Value::Array(vec![]))])),
        ]);
        let blob = codec.encode(&values).unwrap();
        codec.validate_external(blob.as_bytes()).unwrap();
        let spaced = blob
            .as_bytes()
            .chunks(3)
            .map(|chunk| std::str::from_utf8(chunk).unwrap())
            .collect::<Vec<_>>()
            .join(" \r\n\t");
        codec.validate_external(spaced.as_bytes()).unwrap();
        codec
            .validate_external(blob.trim_end_matches('=').as_bytes())
            .unwrap();
    }

    #[test]
    fn malformed_external_frames_do_not_validate() {
        let codec = ValueCodec::new().unwrap();
        let bytes = STANDARD
            .decode(codec.encode(&Value::Long(0)).unwrap())
            .unwrap();
        for length in 0..bytes.len() {
            assert!(
                codec
                    .validate_external(STANDARD.encode(&bytes[..length]).as_bytes())
                    .is_err(),
                "{length}"
            );
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(
            codec
                .validate_external(STANDARD.encode(trailing).as_bytes())
                .is_err()
        );
        assert!(codec.validate_external(&b"invalid@"[..]).is_err());
        let mut boolean = bytes[..10].to_vec();
        boolean.extend([2, 2]);
        assert!(
            codec
                .validate_external(STANDARD.encode(boolean).as_bytes())
                .is_err()
        );
        let mut nonfinite = bytes[..10].to_vec();
        nonfinite.push(6);
        nonfinite.extend(f64::NAN.to_le_bytes());
        assert!(
            codec
                .validate_external(STANDARD.encode(nonfinite).as_bytes())
                .is_err()
        );
        let mut utf8 = bytes[..10].to_vec();
        utf8.extend([10, 2, 255]);
        assert!(
            codec
                .validate_external(STANDARD.encode(utf8).as_bytes())
                .is_err()
        );
    }

    #[test]
    fn external_negative_collection_blocks_keep_published_length_validation() {
        let codec = ValueCodec::new().unwrap();
        let header = STANDARD.decode("wwHioz3/VYAiNw==").unwrap();
        let mut exact = header.clone();
        exact.extend([12, 1, 4, 4, 0, 0]);
        codec
            .validate_external(STANDARD.encode(exact).as_bytes())
            .unwrap();
        for size in [1, 2, 6] {
            let mut bytes = header.clone();
            bytes.extend([12, 1, size, 4, 0, 0]);
            assert!(
                codec
                    .validate_external(STANDARD.encode(bytes).as_bytes())
                    .is_err(),
                "declared block size byte {size}"
            );
        }
    }
}
