//! How deep the lists and maps of a payload may nest.
use super::{CodecError, HEADER_LEN};

/// What every SDK decodes. Each list and each map is one level, also an empty
/// one, and so is the list of a step's arguments.
pub(super) const MAX_LEVELS: usize = 1024;

/// Refuses a frame that nests deeper, before it is decoded.
pub(super) fn check(frame: &[u8]) -> Result<(), CodecError> {
    match levels(frame.get(HEADER_LEN..).unwrap_or_default()) {
        Some(levels) if levels > MAX_LEVELS => Err(CodecError::TooManyLevels),
        // Bytes that aren't a protocol Value are the decoder's to refuse.
        _ => Ok(()),
    }
}

/// The levels of a datum, or the first number above the limit. It reads the
/// datum as the decoder does, but without recursion. Every step takes at least
/// a byte, so a forged count or length ends with the input. `None` is where the
/// decoder stops, too.
pub(super) fn levels(mut input: &[u8]) -> Option<usize> {
    let input = &mut input;
    let mut deepest = 0;
    // The open lists and maps: the values left in the block, and whether each has a key.
    let mut open: Vec<(u64, bool)> = Vec::new();
    loop {
        match long(input)? {
            0 => {}
            1 => skip(input, 1)?,
            2 => _ = long(input)?,
            3 => skip(input, 8)?,
            4 | 5 => text(input)?,
            branch @ (6 | 7) => {
                open.push((0, branch == 7));
                deepest = deepest.max(open.len());
                if deepest > MAX_LEVELS {
                    return Some(deepest);
                }
            }
            _ => return None,
        }
        // On to the next value, behind the blocks and collections that end here.
        loop {
            let Some((left, keyed)) = open.last_mut() else { return Some(deepest) };
            if *left == 0 {
                let count = long(input)?;
                if count < 0 {
                    long(input)?; // the block's size in bytes
                }
                *left = count.unsigned_abs();
            }
            if *left == 0 {
                open.pop();
                continue;
            }
            *left -= 1;
            if *keyed {
                text(input)?;
            }
            break;
        }
    }
}

/// Avro's zig-zag long. Like Apache's reader, it ignores what a tenth byte has too much.
fn long(input: &mut &[u8]) -> Option<i64> {
    let mut zigzag = 0;
    for shift in (0..64).step_by(7) {
        let byte = *input.split_off_first()?;
        zigzag |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some((zigzag >> 1) as i64 ^ -((zigzag & 1) as i64));
        }
    }
    None
}

/// A string or bytes: the length and what it holds.
fn text(input: &mut &[u8]) -> Option<()> {
    let length = usize::try_from(long(input)?).ok()?;
    skip(input, length)
}

fn skip(input: &mut &[u8], length: usize) -> Option<()> {
    input.split_off(..length).map(drop)
}

#[cfg(test)]
mod tests {
    use super::super::ValueCodec;
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    const HEADER: [u8; HEADER_LEN] = [0xc3, 0x01, 0xe2, 0xa3, 0x3d, 0xff, 0x55, 0x80, 0x22, 0x37];

    /// Lists around `inner`.
    fn lists(levels: usize, inner: &[u8]) -> Vec<u8> {
        [&HEADER[..], &[12, 2].repeat(levels), inner, &vec![0; levels]].concat()
    }

    fn refused(frame: &[u8]) -> bool {
        let codec = ValueCodec::new().unwrap();
        let blob = STANDARD.encode(frame);
        let refused = matches!(codec.decode(&blob), Err(CodecError::TooManyLevels));
        assert_eq!(matches!(codec.decode_ordered(&blob), Err(CodecError::TooManyLevels)), refused);
        // This reader counts while it reads, so it goes as deep as the limit.
        with_stack(move || assert_eq!(ValueCodec::new().unwrap().validate_external(blob.as_bytes()).is_err(), refused));
        refused
    }

    /// A debug build needs a larger stack than a test thread's for the most levels.
    fn with_stack(test: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new().stack_size(512 * 1024 * 1024).spawn(test).unwrap().join().unwrap();
    }

    #[test]
    fn exactly_the_levels_that_an_sdk_decodes_are_taken() {
        with_stack(|| {
            for (levels, more) in [(MAX_LEVELS, false), (MAX_LEVELS + 1, true)] {
                assert_eq!(refused(&lists(levels, &[0])), more, "{levels} lists around a null");
                assert_eq!(refused(&lists(levels - 1, &[12, 0])), more, "{levels} lists, the innermost empty");
                assert_eq!(refused(&lists(levels - 1, &[14, 0])), more, "{levels} levels, the innermost an empty map");
            }
            let fixture: serde_json::Value = serde_json::from_str(include_str!("../../tests/Fixtures/Codec/payload-levels-v1.json")).unwrap();
            for (name, blob) in fixture["payloads"].as_object().unwrap() {
                assert_eq!(refused(&STANDARD.decode(blob.as_str().unwrap()).unwrap()), name.ends_with("-1025"), "{name}");
            }
        });
    }

    #[test]
    fn a_payload_nested_far_deeper_is_refused() {
        assert!(refused(&lists(500_000, &[0])));
        // The same in maps with a key each, in blocks that give their size, and behind other values.
        let maps = [&HEADER[..], &[14, 2, 2, b'k'].repeat(500_000)].concat();
        assert!(refused(&maps));
        let sized = [&HEADER[..], &[12, 1, 0x80, 0x80, 0x80, 0x80, 0x10].repeat(500_000)].concat();
        assert!(refused(&sized));
        let behind = [&HEADER[..], &[12, 14, 0, 2, 2, 4, 9, 6, 0, 0, 0, 0, 0, 0, 0, 0, 8, 2, 7, 10, 2, b's'], &[12, 2].repeat(500_000)].concat();
        assert!(refused(&behind));
        // A branch written with ten bytes, of which the last has bits too many.
        let long = [&HEADER[..], &[0x8c, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02, 2].repeat(100_000)].concat();
        assert!(refused(&long));
    }

    #[test]
    fn a_forged_count_or_length_ends_with_the_input() {
        let most = [0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
        let least = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
        for forged in [most, least] {
            for branch in [8, 10, 12, 14] {
                assert_eq!(levels(&[&[branch], &forged[..]].concat()), None);
                assert_eq!(levels(&[&[branch], &forged[..], &[0; 9]].concat()), None);
            }
        }
    }
}
