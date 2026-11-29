//! Structural validation of opaque ProtectedValue v1 frames. Runtime callers
//! choose the allowed payload boundaries. Only the SDK can authenticate or open
//! the ciphertext.
use std::sync::OnceLock;

use apache_avro::{GenericSingleObjectReader, Schema, types::Value as Datum};
use base64::{Engine, engine::general_purpose::STANDARD};

use super::{CodecError, CompleteInput};

const HEADER: [u8; 10] = [0xc3, 0x01, 0x0b, 0xa7, 0x0c, 0x3f, 0xd6, 0xc3, 0x11, 0xca];
const ALGORITHM: &str = "xchacha20poly1305-ietf";
const SCHEMA: &str = include_str!("../../schema/durable_workflow.protocol.ProtectedValue.v1.avsc");

fn reader() -> Result<&'static GenericSingleObjectReader, CodecError> {
    static READER: OnceLock<GenericSingleObjectReader> = OnceLock::new();
    if let Some(reader) = READER.get() {
        return Ok(reader);
    }
    let reader = GenericSingleObjectReader::builder()
        .schema(Schema::parse_str(SCHEMA)?)
        .build()?;
    Ok(READER.get_or_init(|| reader))
}

/// `None` leaves a non-protected frame to its existing decoder.
pub(crate) fn protected_frame(blob: &str) -> Option<Result<(), CodecError>> {
    let mut header = [0u8; 12];
    let prefix = blob.as_bytes().get(..16)?;
    let count = STANDARD.decode_slice(prefix, &mut header).ok()?;
    header[..count].starts_with(&HEADER).then(|| validate(blob))
}

fn validate(blob: &str) -> Result<(), CodecError> {
    let unsupported = CodecError::UnsupportedProtectedEnvelope;
    let bytes = STANDARD
        .decode(blob)
        .map_err(|_| CodecError::UnsupportedProtectedEnvelope)?;
    let mut input = CompleteInput {
        remaining: &bytes,
        truncated: false,
    };
    let fields = match reader()?.read_value(&mut input) {
        Ok(Datum::Record(fields)) if !input.truncated && input.remaining.is_empty() => fields,
        _ => return Err(unsupported),
    };
    match fields.as_slice() {
        [
            (_, Datum::Int(1)),
            (_, Datum::String(algorithm)),
            (_, Datum::String(key_id)),
            (_, Datum::Bytes(nonce)),
            (_, Datum::Bytes(ciphertext)),
        ] if algorithm == ALGORITHM
            && !key_id.is_empty()
            && key_id.len() <= 128
            && key_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
            && nonce.len() == 24
            && ciphertext.len() >= 16 =>
        {
            Ok(())
        }
        _ => Err(unsupported),
    }
}
