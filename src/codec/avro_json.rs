//! Bounded Avro JSON reader for the compiled protocol Value schema.

use std::collections::HashSet;

use base64::{Engine, engine::general_purpose::STANDARD};

use super::{
    OrderedValue as Value, ValueCodec,
    validation::{INLINE_V1_MAX_DEPTH, INLINE_V1_MAX_VALUES},
    wire_order,
};

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum AvroJsonError {
    #[error("invalid Avro JSON Value datum")]
    InvalidDatum,
    #[error("Avro JSON Value map has a duplicate key")]
    DuplicateMapKey,
    #[error("Avro JSON Value long must be a signed 64-bit decimal integer")]
    InvalidLong,
    #[error("Avro JSON Value double must be a finite JSON number")]
    InvalidDouble,
    #[error("Avro JSON Value bytes must use code points 0 through 255")]
    InvalidBytes,
    #[error("Avro JSON Value depth limit exceeded")]
    DepthLimit,
    #[error("Avro JSON Value count limit exceeded")]
    ValueLimit,
    #[error("Avro JSON Value input exceeds the payload byte limit")]
    InputSize,
    #[error("canonical Avro Value blob exceeds the payload byte limit")]
    OutputSize,
    #[error("could not encode the canonical Avro Value")]
    Encode,
}

impl ValueCodec {
    /// Transcodes a raw Avro JSON Value datum to a base64 Avro single-object blob.
    /// Each map's entries are written in the order its JSON members were sent
    /// (Server #1794), so the stored order is the writer's in either encoding.
    /// The caller supplies the ordinary payload byte limit for both input and output.
    pub fn transcode_avro_json(
        &self,
        json: &[u8],
        max_payload_bytes: usize,
    ) -> Result<String, AvroJsonError> {
        if json.len() > max_payload_bytes {
            return Err(AvroJsonError::InputSize);
        }
        let mut reader = Reader {
            remaining: json,
            values_left: INLINE_V1_MAX_VALUES,
        };
        let value = reader.value(0)?;
        if reader.peek().is_some() {
            return Err(AvroJsonError::InvalidDatum);
        }

        // Map entries keep their member order. Check the padded size before
        // allocating the base64 string.
        let binary = wire_order::ordered_frame(&value).map_err(|_| AvroJsonError::Encode)?;
        match base64::encoded_len(binary.len(), true) {
            Some(size) if size <= max_payload_bytes => Ok(STANDARD.encode(binary)),
            _ => Err(AvroJsonError::OutputSize),
        }
    }
}

/// Fixed-shape cursor. Only array and map branches recurse, one step per
/// logical Value. Strings and number tokens are bounded by the input slice.
struct Reader<'a> {
    remaining: &'a [u8],
    values_left: usize,
}

impl<'a> Reader<'a> {
    fn value(&mut self, depth: usize) -> Result<Value, AvroJsonError> {
        if depth > INLINE_V1_MAX_DEPTH {
            return Err(AvroJsonError::DepthLimit);
        }
        self.values_left = self
            .values_left
            .checked_sub(1)
            .ok_or(AvroJsonError::ValueLimit)?;
        self.expect(b'{')?;
        self.field("value")?;
        let value = if self.literal(b"null") {
            Value::Null
        } else {
            let value = self.branch(depth)?;
            self.expect(b'}')?;
            value
        };
        self.expect(b'}')?;
        Ok(value)
    }

    fn branch(&mut self, depth: usize) -> Result<Value, AvroJsonError> {
        self.expect(b'{')?;
        let full_name = self.string()?;
        let name = full_name
            .strip_prefix("durable_workflow.protocol.")
            .ok_or(AvroJsonError::InvalidDatum)?;
        self.expect(b':')?;
        self.expect(b'{')?;
        let value = match name {
            "BooleanValue" => {
                self.field("boolean")?;
                if self.literal(b"true") {
                    Value::Boolean(true)
                } else if self.literal(b"false") {
                    Value::Boolean(false)
                } else {
                    return Err(AvroJsonError::InvalidDatum);
                }
            }
            "LongValue" => {
                self.field("long")?;
                Value::Long(self.long()?)
            }
            "DoubleValue" => {
                self.field("double")?;
                let double = serde_json::from_slice::<f64>(self.number())
                    .map_err(|_| AvroJsonError::InvalidDouble)?;
                if !double.is_finite() {
                    return Err(AvroJsonError::InvalidDouble);
                }
                Value::Double(double)
            }
            "BytesValue" => {
                self.field("bytes")?;
                let bytes = self
                    .string()?
                    .chars()
                    .map(|code_point| u8::try_from(u32::from(code_point)))
                    .collect::<Result<_, _>>()
                    .map_err(|_| AvroJsonError::InvalidBytes)?;
                Value::Bytes(bytes)
            }
            "StringValue" => {
                self.field("string")?;
                Value::String(self.string()?)
            }
            "ArrayValue" => {
                self.field("items")?;
                Value::Array(self.array(depth + 1)?)
            }
            "MapValue" => {
                self.field("entries")?;
                Value::Map(self.map(depth + 1)?)
            }
            _ => return Err(AvroJsonError::InvalidDatum),
        };
        self.expect(b'}')?;
        Ok(value)
    }

    fn array(&mut self, depth: usize) -> Result<Vec<Value>, AvroJsonError> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        if !self.take(b']') {
            loop {
                items.push(self.value(depth)?);
                if self.take(b']') {
                    break;
                }
                self.expect(b',')?;
            }
        }
        Ok(items)
    }

    /// Map entries in member order. A repeated key is refused.
    fn map(&mut self, depth: usize) -> Result<Vec<(String, Value)>, AvroJsonError> {
        self.expect(b'{')?;
        let mut entries = Vec::new();
        let mut keys = HashSet::new();
        if !self.take(b'}') {
            loop {
                let key = self.string()?;
                if !keys.insert(key.clone()) {
                    return Err(AvroJsonError::DuplicateMapKey);
                }
                self.expect(b':')?;
                entries.push((key, self.value(depth)?));
                if self.take(b'}') {
                    break;
                }
                self.expect(b',')?;
            }
        }
        Ok(entries)
    }

    fn field(&mut self, expected: &str) -> Result<(), AvroJsonError> {
        if self.string()? != expected {
            return Err(AvroJsonError::InvalidDatum);
        }
        self.expect(b':')
    }

    fn string(&mut self) -> Result<String, AvroJsonError> {
        if self.peek() != Some(b'"') {
            return Err(AvroJsonError::InvalidDatum);
        }
        let mut escaped = false;
        for (index, byte) in self.remaining.iter().copied().enumerate().skip(1) {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                let (token, remaining) = self.remaining.split_at(index + 1);
                self.remaining = remaining;
                // Let serde_json validate UTF-8, escapes, and surrogate pairs.
                return serde_json::from_slice(token).map_err(|_| AvroJsonError::InvalidDatum);
            }
        }
        Err(AvroJsonError::InvalidDatum)
    }

    fn long(&mut self) -> Result<i64, AvroJsonError> {
        let token = self.number();
        match token.strip_prefix(b"-").unwrap_or(token) {
            b"0" => Ok(0),
            [b'1'..=b'9', digits @ ..] if digits.iter().all(u8::is_ascii_digit) => {
                std::str::from_utf8(token)
                    .ok()
                    .and_then(|number| number.parse().ok())
                    .ok_or(AvroJsonError::InvalidLong)
            }
            _ => Err(AvroJsonError::InvalidLong),
        }
    }

    fn number(&mut self) -> &'a [u8] {
        self.skip_whitespace();
        let size = self
            .remaining
            .iter()
            .take_while(|byte| matches!(byte, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E'))
            .count();
        let (token, remaining) = self.remaining.split_at(size);
        self.remaining = remaining;
        token
    }

    fn skip_whitespace(&mut self) {
        let whitespace = self
            .remaining
            .iter()
            .take_while(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
            .count();
        self.remaining = &self.remaining[whitespace..];
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_whitespace();
        self.remaining.first().copied()
    }

    fn literal(&mut self, literal: &[u8]) -> bool {
        self.skip_whitespace();
        if let Some(remaining) = self.remaining.strip_prefix(literal) {
            self.remaining = remaining;
            true
        } else {
            false
        }
    }

    fn take(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.remaining = &self.remaining[1..];
            true
        } else {
            false
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), AvroJsonError> {
        self.take(byte)
            .then_some(())
            .ok_or(AvroJsonError::InvalidDatum)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAYLOAD_LIMIT: usize = 2 * 1024 * 1024;
    const NULL: &str = r#"{"value":null}"#;

    #[derive(serde::Deserialize)]
    struct Fixture {
        valid: Vec<Valid>,
        invalid: Vec<Invalid>,
    }
    #[derive(serde::Deserialize)]
    struct Valid {
        id: String,
        avro_json: String,
        wire_base64: String,
    }
    #[derive(serde::Deserialize)]
    struct Invalid {
        id: String,
        avro_json: String,
        error: String,
    }

    fn fixture(text: &str) -> Fixture {
        serde_json::from_str(text).unwrap()
    }

    fn assert_refusals(codec: &ValueCodec, fixture: &Fixture) {
        for case in &fixture.invalid {
            let expected = match case.error.as_str() {
                "invalid_datum" => AvroJsonError::InvalidDatum,
                "duplicate_map_key" => AvroJsonError::DuplicateMapKey,
                "invalid_long" => AvroJsonError::InvalidLong,
                "invalid_double" => AvroJsonError::InvalidDouble,
                "invalid_bytes" => AvroJsonError::InvalidBytes,
                other => panic!("unknown vector error: {other}"),
            };
            let actual = codec.transcode_avro_json(case.avro_json.as_bytes(), PAYLOAD_LIMIT);
            assert_eq!(actual, Err(expected), "{}", case.id);
        }
    }

    /// The v2 vectors (Server #1794) pin the bytes: every map is written in
    /// the order of its JSON members.
    #[test]
    fn shared_value_vectors_match_the_member_order_binary_writer() {
        let fixture = fixture(include_str!("../../tests/Fixtures/Codec/avro-json-value-v2.json"));
        let codec = ValueCodec::new().unwrap();
        for case in &fixture.valid {
            let actual = codec.transcode_avro_json(case.avro_json.as_bytes(), PAYLOAD_LIMIT);
            assert_eq!(actual.as_ref(), Ok(&case.wire_base64), "{}", case.id);
        }
        assert_refusals(&codec, &fixture);
    }

    /// The v1 vectors pinned UTF-8 key order. Their values still hold: each
    /// conversion decodes to the value of the v1 bytes, and only a map whose
    /// members were not already in key order has other bytes.
    #[test]
    fn v1_vectors_keep_their_values() {
        let fixture = fixture(include_str!("../../tests/Fixtures/Codec/avro-json-value-v1.json"));
        let codec = ValueCodec::new().unwrap();
        let mut reordered = Vec::new();
        for case in &fixture.valid {
            let actual = codec.transcode_avro_json(case.avro_json.as_bytes(), PAYLOAD_LIMIT).unwrap();
            assert_eq!(codec.decode(&actual).unwrap(), codec.decode(&case.wire_base64).unwrap(), "{}", case.id);
            if actual != case.wire_base64 {
                reordered.push(case.id.as_str());
            }
        }
        assert_eq!(reordered, ["nested-map-reversed"]);
        assert_refusals(&codec, &fixture);
    }

    /// Server #1794: the stored order is the writer's. A map's members keep
    /// their order at every depth, and a projection of the stored bytes
    /// converts back to the same bytes.
    #[test]
    fn map_members_keep_their_order_at_every_depth() {
        let codec = ValueCodec::new().unwrap();
        let long = |n: i64| format!(r#"{{"value":{{"durable_workflow.protocol.LongValue":{{"long":{n}}}}}}}"#);
        let map = |body: String| format!(r#"{{"value":{{"durable_workflow.protocol.MapValue":{{"entries":{{{body}}}}}}}}}"#);
        let inner = map(format!(r#""z":{},"m":{},"a":{}"#, long(1), long(2), long(3)));
        let datum = format!(r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{}]}}}}}}"#,
            map(format!(r#""b":{inner},"a":{}"#, long(4))));
        let blob = codec.transcode_avro_json(datum.as_bytes(), PAYLOAD_LIMIT).unwrap();
        let ordered = |entries: Vec<(&str, Value)>| Value::Map(entries.into_iter().map(|(key, value)| (key.to_owned(), value)).collect());
        let expected = Value::Array(vec![ordered(vec![
            ("b", ordered(vec![("z", Value::Long(1)), ("m", Value::Long(2)), ("a", Value::Long(3))])),
            ("a", Value::Long(4)),
        ])]);
        assert_eq!(codec.decode_ordered(&blob).unwrap(), expected);
        assert_eq!(blob, codec.encode_ordered_value(&expected).unwrap());
        // The same members in another order are other bytes of the same value.
        let sorted = format!(r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{}]}}}}}}"#,
            map(format!(r#""a":{},"b":{}"#, long(4), map(format!(r#""a":{},"m":{},"z":{}"#, long(3), long(2), long(1))))));
        let other = codec.transcode_avro_json(sorted.as_bytes(), PAYLOAD_LIMIT).unwrap();
        assert_ne!(other, blob);
        assert_eq!(codec.decode(&other).unwrap(), codec.decode(&blob).unwrap());
    }

    #[test]
    fn rejects_invalid_utf8_as_bytes_text_or_map_key() {
        let codec = ValueCodec::new().unwrap();
        for json in [
            br#"{"value":{"durable_workflow.protocol.BytesValue":{"bytes":"?"}}}"#.as_slice(),
            br#"{"value":{"durable_workflow.protocol.StringValue":{"string":"?"}}}"#,
            br#"{"value":{"durable_workflow.protocol.MapValue":{"entries":{"?":{"value":null}}}}}"#,
        ] {
            let mut malformed = json.to_vec();
            let index = malformed.iter().position(|byte| *byte == b'?').unwrap();
            malformed[index] = 0xff;
            assert_eq!(
                codec.transcode_avro_json(&malformed, PAYLOAD_LIMIT),
                Err(AvroJsonError::InvalidDatum)
            );
        }
    }

    #[test]
    fn caps_logical_depth_across_array_and_map_branches() {
        let codec = ValueCodec::new().unwrap();
        let mut datum = NULL.to_owned();
        for layer in 0..INLINE_V1_MAX_DEPTH {
            datum = if layer % 2 == 0 {
                format!(
                    r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{datum}]}}}}}}"#
                )
            } else {
                format!(
                    r#"{{"value":{{"durable_workflow.protocol.MapValue":{{"entries":{{"x":{datum}}}}}}}}}"#
                )
            };
        }
        assert!(
            codec
                .transcode_avro_json(datum.as_bytes(), PAYLOAD_LIMIT)
                .is_ok()
        );
        let deeper = format!(
            r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{datum}]}}}}}}"#
        );
        assert_eq!(
            codec.transcode_avro_json(deeper.as_bytes(), PAYLOAD_LIMIT),
            Err(AvroJsonError::DepthLimit)
        );
    }

    #[test]
    fn caps_logical_count_including_the_root() {
        let codec = ValueCodec::new().unwrap();
        let transcode = |item_count| {
            let items = vec![NULL; item_count].join(",");
            let datum = format!(
                r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{items}]}}}}}}"#
            );
            codec.transcode_avro_json(datum.as_bytes(), PAYLOAD_LIMIT)
        };
        assert!(transcode(INLINE_V1_MAX_VALUES - 1).is_ok());
        assert_eq!(
            transcode(INLINE_V1_MAX_VALUES),
            Err(AvroJsonError::ValueLimit)
        );
    }

    #[test]
    fn checks_raw_input_and_padded_base64_limits_independently() {
        let codec = ValueCodec::new().unwrap();
        let padded_null = format!("{NULL}{:64}", "");
        let datum = padded_null.as_bytes();
        assert!(codec.transcode_avro_json(datum, datum.len()).is_ok());
        assert_eq!(
            codec.transcode_avro_json(datum, datum.len() - 1),
            Err(AvroJsonError::InputSize)
        );

        let text = "x".repeat(501);
        let datum = format!(
            r#"{{"value":{{"durable_workflow.protocol.StringValue":{{"string":"{text}"}}}}}}"#
        );
        let blob = codec
            .transcode_avro_json(datum.as_bytes(), PAYLOAD_LIMIT)
            .unwrap();
        assert!(blob.ends_with('='));
        assert!(blob.len() > datum.len());
        assert!(
            codec
                .transcode_avro_json(datum.as_bytes(), blob.len())
                .is_ok()
        );
        assert_eq!(
            codec.transcode_avro_json(datum.as_bytes(), blob.len() - 1),
            Err(AvroJsonError::OutputSize)
        );
    }
}
