//! Structural validation of the fixed ProtectedValue v1 record. The Server
//! checks framing and bounds without materializing ciphertext or opening it.
use std::io::{self, Read};

use base64::{Engine, engine::general_purpose::STANDARD, read::DecoderReader};

use super::CodecError;

const HEADER: [u8; 10] = [0xc3, 0x01, 0x0b, 0xa7, 0x0c, 0x3f, 0xd6, 0xc3, 0x11, 0xca];
const ALGORITHM: &[u8] = b"xchacha20poly1305-ietf";
pub(crate) const PROTECTED_PREFIX_LEN: usize = 16;

pub(crate) fn protected_prefix(bytes: &[u8]) -> bool {
    let Some(prefix) = bytes.get(..PROTECTED_PREFIX_LEN) else {
        return false;
    };
    let mut header = [0u8; 12];
    STANDARD
        .decode_slice(prefix, &mut header)
        .is_ok_and(|count| header[..count].starts_with(&HEADER))
}

/// `None` leaves other frames to the existing Value decoder.
pub(crate) fn protected_frame(blob: &str) -> Option<Result<(), CodecError>> {
    protected_prefix(blob.as_bytes()).then(|| validate_protected(blob.as_bytes()))
}

pub(crate) fn validate_protected(source: impl Read) -> Result<(), CodecError> {
    let mut decoded = DecoderReader::new(source, &STANDARD);
    validate(&mut decoded).ok_or(CodecError::UnsupportedProtectedEnvelope)
}

fn validate(input: &mut impl Read) -> Option<()> {
    if read_array::<10>(input)? != HEADER || unsigned_varint(input)? != 2 {
        return None;
    }
    if length(input)? != ALGORITHM.len() as u64 || read_array::<22>(input)?.as_slice() != ALGORITHM
    {
        return None;
    }
    let key_length = length(input)?;
    if !(1..=128).contains(&key_length) {
        return None;
    }
    let mut key = [0; 128];
    let key = &mut key[..key_length as usize];
    input.read_exact(key).ok()?;
    if !key
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(byte))
    {
        return None;
    }
    if length(input)? != 24 {
        return None;
    }
    read_array::<24>(input)?;
    let ciphertext_length = length(input)?;
    if ciphertext_length < 16
        || io::copy(&mut input.take(ciphertext_length), &mut io::sink()).ok()? != ciphertext_length
    {
        return None;
    }
    let mut trailing = [0];
    (input.read(&mut trailing).ok()? == 0).then_some(())
}

fn read_array<const N: usize>(input: &mut impl Read) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

/// Avro encodes a signed int or long as a zig-zag unsigned varint. The
/// metadata above only accepts the unsigned encoding of nonnegative values.
fn unsigned_varint(input: &mut impl Read) -> Option<u64> {
    let mut value = 0;
    for shift in (0..=63).step_by(7) {
        let [byte] = read_array::<1>(input)?;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn length(input: &mut impl Read) -> Option<u64> {
    let encoded = unsigned_varint(input)?;
    (encoded & 1 == 0).then_some(encoded >> 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use apache_avro::{GenericSingleObjectWriter, Schema, types::Value};

    #[test]
    fn validates_the_canonical_avro_schema_and_streams_the_whole_ciphertext() {
        let schema = Schema::parse_str(include_str!(
            "../../schema/durable_workflow.protocol.ProtectedValue.v1.avsc"
        ))
        .unwrap();
        let datum = Value::Record(vec![
            ("dw_protected".into(), Value::Int(1)),
            (
                "alg".into(),
                Value::String(String::from_utf8(ALGORITHM.into()).unwrap()),
            ),
            ("key_id".into(), Value::String("key.v1:rotation".into())),
            ("nonce".into(), Value::Bytes(vec![0; 24])),
            ("ciphertext".into(), Value::Bytes(vec![0; 3 * 1024 * 1024])),
        ]);
        let mut frame = Vec::new();
        GenericSingleObjectWriter::new_with_capacity(&schema, 0)
            .unwrap()
            .write_value_ref(&datum, &mut frame)
            .unwrap();
        let blob = STANDARD.encode(&frame);
        protected_frame(&blob).expect("recognized frame").unwrap();
        assert!(validate_protected(format!("{blob}\n").as_bytes()).is_err());
        assert!(validate_protected(STANDARD.encode(&frame[..frame.len() - 1]).as_bytes()).is_err());
        frame.push(0);
        assert!(validate_protected(STANDARD.encode(frame).as_bytes()).is_err());
    }
}
