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

    #[test]
    fn fuzz_protected_frames_accepts_valid_and_rejects_hostile_without_panics() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
        }
        fn write_zigzag(out: &mut Vec<u8>, value: i64) {
            let mut u = ((value << 1) ^ (value >> 63)) as u64;
            while u >= 0x80 {
                out.push(((u as u8) & 0x7f) | 0x80);
                u >>= 7;
            }
            out.push(u as u8);
        }
        fn make_frame(key_id: &[u8], nonce_len: usize, ct_len: usize, rng: &mut Rng) -> Vec<u8> {
            let mut buf = Vec::new();
            buf.extend_from_slice(&HEADER);
            write_zigzag(&mut buf, 1);
            write_zigzag(&mut buf, ALGORITHM.len() as i64);
            buf.extend_from_slice(ALGORITHM);
            write_zigzag(&mut buf, key_id.len() as i64);
            buf.extend_from_slice(key_id);
            write_zigzag(&mut buf, nonce_len as i64);
            for _ in 0..nonce_len {
                buf.push(rng.next() as u8);
            }
            write_zigzag(&mut buf, ct_len as i64);
            for _ in 0..ct_len {
                buf.push(rng.next() as u8);
            }
            buf
        }
        let key_chars = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._:-";
        let mut rng = Rng(0x9a07_ec7e_d123_4567);

        for _ in 0..500 {
            let klen = 1 + (rng.next() as usize % 64);
            let key: Vec<u8> = (0..klen)
                .map(|_| key_chars[(rng.next() as usize) % key_chars.len()])
                .collect();
            let ct_len = 16 + (rng.next() as usize % 256);
            let mut frame = make_frame(&key, 24, ct_len, &mut rng);
            let blob = STANDARD.encode(&frame);
            assert!(protected_prefix(blob.as_bytes()));
            protected_frame(&blob).expect("recognized").expect("valid frame");
            let cut = 1 + (rng.next() as usize % (frame.len() - 1));
            assert!(validate_protected(STANDARD.encode(&frame[..cut]).as_bytes()).is_err());
            frame.push((rng.next() & 0xff) as u8);
            assert!(validate_protected(STANDARD.encode(&frame).as_bytes()).is_err());
        }

        let base_valid = make_frame(b"k1", 24, 32, &mut rng);
        for case in 0..2500 {
            let mut raw = if case % 3 == 0 {
                let mut mutated = base_valid.clone();
                let flips = 1 + (rng.next() as usize % 6);
                for _ in 0..flips {
                    let pos = (rng.next() as usize) % mutated.len();
                    mutated[pos] ^= (rng.next() & 0xff) as u8;
                }
                mutated
            } else if case % 3 == 1 {
                let mut hostile = HEADER.to_vec();
                let extra = 1 + (rng.next() as usize % 48);
                for _ in 0..extra {
                    hostile.push(if rng.next() % 2 == 0 { 0xff } else { (rng.next() & 0xff) as u8 });
                }
                hostile
            } else {
                let len = rng.next() as usize % 96;
                (0..len).map(|_| (rng.next() & 0xff) as u8).collect()
            };
            let encoded = STANDARD.encode(&raw);
            let _ = protected_prefix(encoded.as_bytes());
            let _ = protected_frame(&encoded);
            let _ = validate_protected(encoded.as_bytes());
            raw.truncate(raw.len().min(64));
            let _ = validate_protected(raw.as_slice());
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(14)]
    fn protected_unsigned_varint_and_length_never_panic() {
        let buf: [u8; 12] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let mut slice = &buf[..len];
        let _ = unsigned_varint(&mut slice);
        let mut slice2 = &buf[..len];
        if let Some(decoded) = length(&mut slice2) {
            assert!(decoded <= (u64::MAX >> 1));
        }
    }

    #[kani::proof]
    #[kani::unwind(16)]
    fn protected_validate_never_panics_on_bounded_frames() {
        let buf: [u8; 20] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let mut slice = &buf[..len];
        let res = validate(&mut slice);
        // Any valid ProtectedValue frame requires at least header (10) + version (1)
        // + alg (23) + key_id (>=2) + nonce (25) + ciphertext (>=17) = 78 bytes,
        // so any frame <= 20 bytes must be refused without panicking.
        assert!(res.is_none());
    }
}
